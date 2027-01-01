use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use crate::audio_pipeline::QueueObservation;
use crate::proxy::call_end_fade::{CallEndFade, CallEndSignal};
use catplay_carplay::{
    audio::{
        AudioPlayer, AudioPlayerEvent, AudioRecorder, AudioRecorderControl, AudioRecorderEvent, AudioStreamBasicDescription, BacklogTrim,
        RingConsumer, RingProducer,
    },
    carplay_tx::TeardownGuard,
    msg::StreamType,
    rtsp_frame::{RtspError, RtspResult},
};
use log::info;
use tokio::{sync::Notify, task::JoinHandle};

#[derive(Default)]
struct ProxyState {
    source: Option<RingConsumer<i16>>,
    destination: Option<RingProducer<i16>>,
    control: Option<AudioRecorderControl>,
    /// Set for music pairs only.
    call_end_fade: Option<CallEndFade>,
    playing: bool,
    recorder_ready: bool,
    stopped: bool,
    /// Set once the worker has started the RTP consumer. Before that, queued
    /// source PCM is the initial prefill and is never treated as stale.
    recorder_started: bool,
    /// Unread source PCM discarded at explicit pauses (telemetry/tests).
    stale_source_discarded: u64,
    timeline_transferred: u64,
    last_telemetry_at: Option<Instant>,
    last_telemetry_ready: Option<bool>,
}

#[derive(Default)]
struct ProxyShared {
    state: Mutex<ProxyState>,
    wake: Notify,
    audio_observer: Option<crate::status::AudioStatusHandle>,
}

impl ProxyState {
    /// Pause the RTP consumer at the exact producer boundary. The worker only
    /// commits to `destination` under this lock, so every queued sample up to
    /// `written` is stale: the consumer discards it and its encoded packets,
    /// and keeps only PCM committed after a later resume.
    ///
    /// Unread `source` PCM is just as old (typically left behind while the
    /// output was blocked). Without discarding it here, a resume would
    /// transfer it past the destination boundary where it looks fresh. Only
    /// what is readable now is dropped, under the lock, so PCM the player
    /// writes after this pause (fresh resume data) is kept. Before the first
    /// start nothing is discarded, so the initial prefill survives.
    fn pause_recorder(&mut self) {
        if !self.recorder_started {
            if let Some(control) = self.control.as_ref() {
                control.pause();
            }
            return;
        }
        if let Some(source) = self.source.as_mut() {
            let stale = source.stat().readable;
            source.read_commit(stale);
            self.stale_source_discarded += stale as u64;
        }
        let (Some(control), Some(destination)) = (self.control.as_ref(), self.destination.as_mut()) else { return; };
        control.pause_at_boundary(destination.stat().written);
    }
}

impl ProxyShared {
    fn stop(&self, reason: &'static str) {
        let mut state = self.state.lock().unwrap();
        if state.stopped { return; }
        state.stopped = true;
        state.pause_recorder();
        state.source = None;
        state.destination = None;
        drop(state);
        info!("audio pcm proxy stop: reason={reason}");
        // Invalidate session telemetry promptly even if the reciprocal ring
        // owner remains alive. The worker can no longer transfer after Stop.
        if let Some(observer) = self.audio_observer.as_ref() {
            observer.stopped();
        }
        self.wake.notify_one();
    }

    /// No user callbacks run under this lock. Ring endpoints are only touched
    /// under it: the worker transfers, and explicit pauses discard stale PCM
    /// (see `pause_recorder`); otherwise lifecycle callbacks only update state
    /// and wake the worker.
    fn synchronize(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return false;
        }
        let (observation, transferred, ready, playing_now, recorder_ready_now, source_present, destination_present) = {
            let ProxyState {
                source,
                destination,
                control,
                playing,
                recorder_ready,
                recorder_started,
                call_end_fade,
                ..
            } = &mut *state;
            let mut observation = None;
            let ready = *playing && *recorder_ready;
            let playing_now = *playing;
            let recorder_ready_now = *recorder_ready;
            let source_present = source.is_some();
            let destination_present = destination.is_some();
            let mut transferred = 0;
            if let (Some(source), Some(destination), Some(control)) = (source, destination, control) {
                // Read only atomic queue head/capacity values. No media bytes.
                let before = source.stat();
                if ready {
                    // Start before committing: a discard-on-pause consumer
                    // treats PCM queued while paused as stale.
                    if !control.is_running() {
                        control.start();
                        *recorder_started = true;
                    }
                    transferred = match call_end_fade {
                        Some(fade) => fade.transfer(destination, source),
                        None => destination.transfer_from(source),
                    };
                    if transferred > 0 {
                        control.added_data_to_ring();
                    }
                }
                let from = source.stat();
                let to = destination.stat();
                observation = Some(QueueObservation {
                    source_queued: from.readable,
                    output_queued: to.readable,
                    source_capacity: from.capacity,
                    output_capacity: to.capacity,
                    source_overflow: before.overflow,
                    output_overflow: to.overflow,
                    transferred: 0,
                    ready,
                });
            }
            (
                observation,
                transferred,
                ready,
                playing_now,
                recorder_ready_now,
                source_present,
                destination_present,
            )
        };
        // No extra timer and no allocations on most PCM wakeups: at most
        // four queue samples per second, plus immediate readiness changes.
        // Keep the exact cumulative *timeline* count across skipped samples.
        state.timeline_transferred = state
            .timeline_transferred
            .saturating_add(transferred as u64);
        let now = Instant::now();
        let readiness_changed = state.last_telemetry_ready != Some(ready);
        let due = readiness_changed
            || state
                .last_telemetry_at
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_millis(250));
        let observation = if due {
            observation.map(|mut v| {
                v.transferred = state.timeline_transferred;
                state.last_telemetry_at = Some(now);
                state.last_telemetry_ready = Some(ready);
                v
            })
        } else {
            None
        };
        drop(state); // No status/user callbacks under the PCM ring lock.
        if readiness_changed {
            info!(
                "audio pcm proxy readiness: ready={} playing={} recorder_ready={} source_present={} destination_present={} reason=readiness_transition",
                ready, playing_now, recorder_ready_now, source_present, destination_present
            );
        }
        if let (Some(status), Some(value)) = (self.audio_observer.as_ref(), observation) {
            status.observe_pipeline(value);
        }
        true
    }
}

/// Event-driven PCM connection between the player's consumer and the recorder's
/// producer. RTP's recorder owns transmission pacing and backpressure.
pub struct PcmProxyPlayer {
    shared: Arc<ProxyShared>,
    audio_observer: Option<crate::status::AudioStatusHandle>,
    task: JoinHandle<()>,
    guard: Arc<Mutex<Option<TeardownGuard<StreamType>>>>,
}

/// Non-owning control of an existing PCM pair. Revocation stops the bridge
/// synchronously and releases its exact downstream guard, even if endpoints
/// are still retained by the old receiver. It never grants a new stream.
#[derive(Clone)]
pub(crate) struct PcmProxyRevocation {
    shared: Weak<ProxyShared>,
    guard: Weak<Mutex<Option<TeardownGuard<StreamType>>>>,
}

impl PcmProxyRevocation {
    pub(crate) fn alive(&self) -> bool { self.guard.strong_count() != 0 }

    pub(crate) fn revoke(&self) {
        if let Some(shared) = self.shared.upgrade() { shared.stop("route_revoked"); }
        if let Some(guard) = self.guard.upgrade() {
            let old = guard.lock().unwrap().take();
            drop(old);
        }
    }

    /// Serialize guard publication with stop. A late successful car SETUP
    /// must schedule its own teardown, not resurrect a retired audio pair.
    pub(crate) fn install_guard(&self, new_guard: TeardownGuard<StreamType>) -> RtspResult<()> {
        let shared = self.shared.upgrade().ok_or(RtspError::Closed)?;
        let guard = self.guard.upgrade().ok_or(RtspError::Closed)?;
        let state = shared.state.lock().unwrap();
        let mut slot = guard.lock().unwrap();
        if state.stopped || slot.is_some() { return Err(RtspError::Closed); }
        *slot = Some(new_guard);
        Ok(())
    }
}

impl PcmProxyPlayer {
    pub(crate) fn revocation(&self) -> PcmProxyRevocation {
        PcmProxyRevocation { shared: Arc::downgrade(&self.shared), guard: Arc::downgrade(&self.guard) }
    }

    pub fn pair() -> (PcmProxyPlayer, PcmProxyRecorder) {
        Self::pair_with_audio(None)
    }

    /// Observer of actual audio events, not a polling task or audio sampler.
    pub(crate) fn pair_with_audio(audio_observer: Option<crate::status::AudioStatusHandle>) -> (PcmProxyPlayer, PcmProxyRecorder) {
        let shared = Arc::new(ProxyShared {
            audio_observer: audio_observer.clone(),
            ..Default::default()
        });
        let worker = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                worker.wake.notified().await;
                if !worker.synchronize() {
                    break;
                }
            }
        });
        (
            Self {
                shared: shared.clone(),
                audio_observer,
                task,
                guard: Default::default(),
            },
            PcmProxyRecorder {
                shared,
                guard: Default::default(),
                backlog_trim: None,
            },
        )
    }
}

impl AudioPlayer for PcmProxyPlayer {
    type Sample = i16;

    fn init(&mut self, ring: RingConsumer<i16>, _format: AudioStreamBasicDescription) -> RtspResult<()> {
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped || state.source.is_some() {
            return Err(RtspError::DisconnectNow);
        }
        state.source = Some(ring);
        drop(state);
        self.shared.wake.notify_one();
        Ok(())
    }

    fn on_event(&mut self, event: AudioPlayerEvent) {
        if event == AudioPlayerEvent::Stop {
            self.shared.stop("player_stop");
            self.audio_observer.take();
            return;
        }
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped {
            return;
        }
        match event {
            AudioPlayerEvent::Start => state.playing = true,
            AudioPlayerEvent::Pause => {
                state.playing = false;
                state.pause_recorder();
            }
            AudioPlayerEvent::Anchor | AudioPlayerEvent::AddedDataToRing => {}
            AudioPlayerEvent::Stop => unreachable!(),
        }
        drop(state);
        if let Some(observer) = self.audio_observer.as_ref() {
            match event {
                AudioPlayerEvent::Start => {
                    info!("audio player event: stream=active reason=player_start");
                    observer.started();
                }
                AudioPlayerEvent::Pause => {
                    info!("audio player event: stream=stopped reason=player_pause");
                    observer.paused();
                }
                AudioPlayerEvent::Anchor | AudioPlayerEvent::AddedDataToRing => {}
                AudioPlayerEvent::Stop => unreachable!(),
            }
        }
        self.shared.wake.notify_one();
    }
}

impl Drop for PcmProxyPlayer {
    fn drop(&mut self) {
        self.revocation().revoke();
        self.task.abort();
    }
}

pub struct PcmProxyRecorder {
    shared: Arc<ProxyShared>,
    pub guard: Arc<Mutex<Option<TeardownGuard<StreamType>>>>,
    backlog_trim: Option<BacklogTrim>,
}

impl PcmProxyRecorder {
    /// Opt this output into the RTP consumer's music backlog trim. Only for
    /// music; never for voice or microphone pairs.
    pub(crate) fn with_backlog_trim(mut self, trim: Option<BacklogTrim>) -> Self {
        self.backlog_trim = trim;
        self
    }

    /// Ramp resuming audio after a call ends. Only for music.
    pub(crate) fn with_call_end_fade(self, signal: Option<CallEndSignal>) -> Self {
        self.shared.state.lock().unwrap().call_end_fade = signal.map(CallEndFade::new);
        self
    }
}

impl AudioRecorder for PcmProxyRecorder {
    type Sample = i16;

    fn init(&mut self, ring: RingProducer<i16>, format: AudioStreamBasicDescription, control: AudioRecorderControl) -> RtspResult<()> {
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped || state.destination.is_some() {
            return Err(RtspError::DisconnectNow);
        }
        // Configure before the worker can start the control: flush, revoke
        // and stop discard queued PCM at the consumer (see pause_recorder).
        control.set_discard_queued_on_pause(true);
        control.set_backlog_trim(self.backlog_trim);
        if let Some(fade) = state.call_end_fade.as_mut() {
            fade.configure(format.sample_rate as usize, format.channels_per_frame as usize);
        }
        state.destination = Some(ring);
        state.control = Some(control);
        drop(state);
        self.shared.wake.notify_one();
        Ok(())
    }

    fn on_event(&mut self, event: AudioRecorderEvent) {
        if event == AudioRecorderEvent::Stop {
            self.shared.stop("recorder_stop");
            return;
        }
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped {
            return;
        }
        match event {
            AudioRecorderEvent::Start => {
                info!("audio recorder event: recorder_ready=true reason=recorder_start");
                state.recorder_ready = true;
            }
            AudioRecorderEvent::Pause => {
                info!("audio recorder event: recorder_ready=false reason=recorder_pause");
                state.recorder_ready = false;
                state.pause_recorder();
            }
            AudioRecorderEvent::DrainedDataFromRing => {}
            AudioRecorderEvent::Stop => unreachable!(),
        }
        drop(state);
        self.shared.wake.notify_one();
    }
}

impl Drop for PcmProxyRecorder {
    fn drop(&mut self) {
        self.shared.stop("recorder_drop");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::{RingBuffer, RingSegment};
    use std::time::Duration;

    fn format() -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(48_000, 16, 16, 2, false)
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn call_end_ramps_only_a_pair_that_opted_in() {
        for music in [false, true] {
            let signal = CallEndSignal::default();
            let (mut player, recorder) = PcmProxyPlayer::pair();
            let mut recorder = recorder.with_call_end_fade(music.then(|| signal.clone()));
            let (mut input, source) = RingBuffer::spsc(64);
            let (destination, mut output) = RingBuffer::spsc(64);
            player.init(source, format()).unwrap();
            recorder.init(destination, format(), AudioRecorderControl::default()).unwrap();
            recorder.on_event(AudioRecorderEvent::Start);
            player.on_event(AudioPlayerEvent::Start);
            signal.notify();
            input.write(&[10_000; 4]);
            player.on_event(AudioPlayerEvent::AddedDataToRing);
            wait_for(|| output.stat().written == 4).await;
            let mut samples = [0; 4];
            output.read(&mut samples).unwrap();
            assert_eq!(samples[..2], if music { [0, 0] } else { [10_000; 2] });
        }
    }

    #[tokio::test]
    async fn phone_revocation_stops_live_pcm_and_releases_guard_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::proxy_rpc::PhoneSession;
        let a = PhoneSession::default();
        let b = PhoneSession::default();
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (other_player, _other_recorder) = PcmProxyPlayer::pair();
        let route = player.revocation();
        let other = other_player.revocation();
        let a_lease = a.claim_output().unwrap();
        a_lease.register_audio(route.clone()).unwrap();
        let b_lease = b.claim_output().unwrap();
        b_lease.register_audio(other.clone()).unwrap();
        let dropped = Arc::new(AtomicUsize::new(0));
        let count = dropped.clone();
        route.install_guard(TeardownGuard::new(StreamType::MainAudio, move || {
            count.fetch_add(1, Ordering::SeqCst);
        })).unwrap();

        let (mut input, source) = RingBuffer::spsc(64);
        let (destination, mut output) = RingBuffer::spsc(64);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder.init(destination, format(), control.clone()).unwrap();
        recorder.on_event(AudioRecorderEvent::Start);
        player.on_event(AudioPlayerEvent::Start);
        input.write(&[1, 2, 3, 4]);
        player.on_event(AudioPlayerEvent::AddedDataToRing);
        wait_for(|| output.stat().written == 4).await;
        a.retire();
        assert!(!control.is_running());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!other.shared.upgrade().unwrap().state.lock().unwrap().stopped);
        input.write(&[5, 6, 7, 8]);
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        tokio::task::yield_now().await;
        assert_eq!(output.stat().written, 4);
        assert!(!control.is_running());
        a.retire();
        drop(player);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retired_pcm_rejects_late_setup_guard() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::proxy_rpc::PhoneSession;
        let phone = PhoneSession::default();
        let (player, _recorder) = PcmProxyPlayer::pair();
        let route = player.revocation();
        let lease = phone.claim_output().unwrap();
        lease.register_audio(route.clone()).unwrap();
        phone.retire();
        let drops = Arc::new(AtomicUsize::new(0));
        let count = drops.clone();
        assert!(route.install_guard(TeardownGuard::new(StreamType::MainAudio, move || {
            count.fetch_add(1, Ordering::SeqCst);
        })).is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let (late_player, _late_recorder) = PcmProxyPlayer::pair();
        assert!(lease.register_audio(late_player.revocation()).is_err());
        assert!(late_player.shared.state.lock().unwrap().stopped);
    }

    #[tokio::test]
    async fn unequal_rings_refill_on_drain_without_new_player_data() {
        for recorder_first in [false, true] {
            let (mut player, mut recorder) = PcmProxyPlayer::pair();
            let (mut input, source) = RingBuffer::spsc(8192);
            let (mut destination, mut output) = RingBuffer::spsc(8);
            let capacity = destination.capacity();
            let samples: Vec<i16> = (0..capacity * 3 + 112).map(|i| i as i16).collect();
            input.write(&samples);
            let control = AudioRecorderControl::default();
            if recorder_first {
                recorder
                    .init(destination, format(), control.clone())
                    .unwrap();
                recorder.on_event(AudioRecorderEvent::Start);
                player.on_event(AudioPlayerEvent::AddedDataToRing);
                player.on_event(AudioPlayerEvent::Start);
                // Start arriving before the consumer is attached must be retained.
                player.init(source, format()).unwrap();
            } else {
                player.init(source, format()).unwrap();
                recorder
                    .init(destination, format(), control.clone())
                    .unwrap();
                recorder.on_event(AudioRecorderEvent::Start);
                player.on_event(AudioPlayerEvent::Anchor);
                player.on_event(AudioPlayerEvent::AddedDataToRing);
                tokio::task::yield_now().await;
                assert_eq!(input.stat().consumed, 0);
                assert_eq!(output.stat().written, 0);
                assert!(!control.is_running());
                player.on_event(AudioPlayerEvent::Start);
            }
            wait_for(|| input.stat().consumed == capacity && control.is_running()).await;
            let mut received = Vec::new();
            loop {
                let readable = output.stat().readable;
                let mut chunk = vec![0; readable];
                output.read(&mut chunk).unwrap();
                received.extend_from_slice(&chunk);
                if received.len() == samples.len() {
                    break;
                }
                let expected_consumed = (received.len() + capacity).min(samples.len());
                recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
                wait_for(|| input.stat().consumed == expected_consumed).await;
            }
            assert_eq!(received, samples);
            assert_eq!(input.stat().consumed, samples.len());
            recorder.on_event(AudioRecorderEvent::Stop);
            assert!(!control.is_running());
            wait_for(|| player.task.is_finished()).await;
        }
    }

    #[tokio::test]
    async fn missing_timeline_survives_many_partial_transfers() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::<i16>::spsc(8192);
        let capacity = input.capacity();
        input.advance_timeline(capacity + 32);
        input.write(&[7; 128]);
        let total = capacity + 160;
        let (destination, output) = RingBuffer::spsc(8);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder.init(destination, format(), control).unwrap();
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        let mut missing = 0;
        let mut data = Vec::new();
        while missing + data.len() < total {
            let before = input.stat().consumed;
            wait_for(|| input.stat().consumed > before || input.stat().consumed == total).await;
            for segment in output.iter_segments(usize::MAX, false) {
                match segment {
                    RingSegment::Gap(n) => {
                        assert!(data.is_empty());
                        missing += n;
                    }
                    RingSegment::Data(samples) => data.extend_from_slice(samples),
                    other => panic!("unexpected destination segment: {other:?}"),
                }
            }
            recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
        }
        assert_eq!(missing, capacity + 32);
        assert_eq!(data, [7; 128]);
        assert_eq!(input.stat().consumed, total);
    }

    fn drain(output: &mut RingConsumer<i16>) -> Vec<i16> {
        let mut data = vec![0; output.stat().readable];
        output.read(&mut data).unwrap();
        data
    }

    #[tokio::test]
    async fn pause_discards_stale_source_resume_keeps_fresh_pcm_and_stop_is_terminal() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::spsc(8192);
        let (mut destination, mut output) = RingBuffer::spsc(8);
        let capacity = destination.capacity();
        // The output is blocked: one destination of old PCM, one more unread
        // in the source.
        input.write(&vec![1; capacity * 2]);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder
            .init(destination, format(), control.clone())
            .unwrap();
        assert!(control.discard_queued_on_pause());
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        wait_for(|| input.stat().consumed == capacity).await;

        player.on_event(AudioPlayerEvent::Pause);
        assert!(!control.is_running());
        // Old unread source PCM is dropped at the pause, not kept for resume.
        assert_eq!(input.stat().consumed, capacity * 2);
        assert_eq!(input.stat().readable, 0);
        assert_eq!(player.shared.state.lock().unwrap().stale_source_discarded, capacity as u64);
        // The RTP consumer discards the destination up to the pause boundary.
        assert_eq!(drain(&mut output), vec![1; capacity]);
        recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
        // Fresh PCM written after the pause (resume prefill) is preserved.
        input.write(&vec![2; capacity]);
        assert!(player.shared.synchronize());
        assert_eq!(input.stat().consumed, capacity * 2, "paused proxy must not transfer");
        player.on_event(AudioPlayerEvent::Start);
        wait_for(|| input.stat().consumed == capacity * 3 && control.is_running()).await;
        assert_eq!(drain(&mut output), vec![2; capacity]);

        player.on_event(AudioPlayerEvent::Stop);
        assert!(!control.is_running());
        assert!(!control.is_failed(), "boundary pause must not fail a discard-enabled control");
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        assert!(!player.shared.synchronize());
        assert!(!control.is_running());
        assert_eq!(output.stat().readable, 0);
    }

    #[tokio::test]
    async fn blocked_output_pause_leaves_no_stale_source() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::spsc(8192);
        let (mut destination, mut output) = RingBuffer::spsc(8);
        let capacity = destination.capacity();
        input.write(&vec![1; capacity * 3]);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder
            .init(destination, format(), control.clone())
            .unwrap();
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        wait_for(|| input.stat().consumed == capacity).await;

        // The car side pauses its recorder while the output is still full.
        recorder.on_event(AudioRecorderEvent::Pause);
        assert!(!control.is_running());
        assert_eq!(input.stat().readable, 0);
        assert_eq!(drain(&mut output), vec![1; capacity]);
        // The player keeps producing while the output is blocked; that PCM
        // is newer than the pause and is what the resumed stream carries.
        input.write(&vec![3; capacity]);
        recorder.on_event(AudioRecorderEvent::Start);
        wait_for(|| input.stat().consumed == capacity * 4 && control.is_running()).await;
        assert_eq!(drain(&mut output), vec![3; capacity]);
        assert!(!control.is_failed());
    }

    #[tokio::test]
    async fn initial_prefill_is_not_treated_as_stale() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::spsc(8192);
        let (mut destination, mut output) = RingBuffer::spsc(8);
        let capacity = destination.capacity();
        input.write(&vec![5; capacity]);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder
            .init(destination, format(), control.clone())
            .unwrap();
        // Pauses before the first start (setup ordering) keep the prefill.
        player.on_event(AudioPlayerEvent::Pause);
        recorder.on_event(AudioRecorderEvent::Pause);
        assert!(player.shared.synchronize());
        assert_eq!(input.stat().readable, capacity);
        assert_eq!(output.stat().readable, 0, "nothing is committed before start");
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        wait_for(|| input.stat().consumed == capacity && control.is_running()).await;
        assert_eq!(drain(&mut output), vec![5; capacity]);
        assert_eq!(player.shared.state.lock().unwrap().stale_source_discarded, 0);
        assert!(!control.is_failed());
    }
}

#[cfg(test)]
mod status_observation_tests {
    use super::*;
    use crate::status::{Dimensions, RuntimeStatus};
    use std::time::Duration;

    #[tokio::test]
    async fn actual_player_lifecycle_events_drive_only_observed_audio_state() {
        let status = RuntimeStatus::new();
        let reader = status.reader();
        let car = status
            .publisher()
            .car_connected(Dimensions::default(), false);
        let observer = car.begin_audio().unwrap();
        let (mut player, _recorder) = PcmProxyPlayer::pair_with_audio(Some(observer.clone()));
        // An actual successful car SETUP first supplies the negotiated
        // format, and playback must still wait for a real Start event.
        observer.configured(48_000, 2);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "starting"
        );
        player.on_event(AudioPlayerEvent::Start);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "active"
        );
        player.on_event(AudioPlayerEvent::Anchor);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "active"
        );
        player.on_event(AudioPlayerEvent::Pause);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "stopped"
        );
        player.on_event(AudioPlayerEvent::Start);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "active"
        );
        player.on_event(AudioPlayerEvent::Stop);
        assert!(reader.read_audio(Duration::from_secs(60)).is_none());
    }

    #[tokio::test]
    async fn dropped_audio_player_does_not_leave_a_stale_replayable_session() {
        let status = RuntimeStatus::new();
        let reader = status.reader();
        let car = status
            .publisher()
            .car_connected(Dimensions::default(), false);
        let observer = car.begin_audio().unwrap();
        observer.configured(44_100, 2);
        let (mut player, _recorder) = PcmProxyPlayer::pair_with_audio(Some(observer));
        player.on_event(AudioPlayerEvent::Start);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .sample_rate_hz,
            Some(44_100)
        );
        drop(player);
        assert!(reader.read_audio(Duration::from_secs(60)).is_none());
    }
    #[tokio::test]
    async fn real_pcm_forwarder_reports_only_atomic_ring_stats_and_lifecycle() {
        use catplay_carplay::audio::RingBuffer;
        let status = RuntimeStatus::new();
        let reader = status.reader();
        let car = status
            .publisher()
            .car_connected(Dimensions::default(), false);
        let observed = car.begin_audio().unwrap();
        observed.configured(48000, 2);
        let (mut player, mut recorder) = PcmProxyPlayer::pair_with_audio(Some(observed));
        let (mut input, source) = RingBuffer::spsc(16384);
        let (destination, _output) = RingBuffer::spsc(4096);
        let samples = vec![7i16; 10000];
        input.write(&samples);
        let fmt = AudioStreamBasicDescription::fill_pcm(48000, 16, 16, 2, false);
        player.init(source, fmt).unwrap();
        recorder
            .init(destination, fmt, AudioRecorderControl::default())
            .unwrap();
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none(),
            "no sample of the worker until it actually synchronizes"
        );
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        tokio::time::timeout(Duration::from_secs(1), async {
            while reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none_or(|x| x.snapshot.transferred_timeline_samples == 0)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let pipeline = reader
            .read_audio_pipeline(Duration::from_secs(60))
            .unwrap()
            .snapshot;
        assert_eq!(pipeline.sample_rate_hz, 48000);
        assert_eq!(pipeline.channels, 2);
        assert!(pipeline.transfer_ready);
        assert_eq!(pipeline.transferred_timeline_samples, 4096);
        assert_eq!(pipeline.output_capacity_ms, 42);
        assert_eq!(pipeline.output_queued_ms, 42);
        assert_eq!(pipeline.source_queued_ms, 61);
        assert_eq!(pipeline.source_overflow_samples, 0);
        assert_eq!(pipeline.output_overflow_samples, 0);
        player.on_event(AudioPlayerEvent::Stop);
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none(),
            "audio stop must invalidate queue telemetry immediately"
        );
    }
    #[tokio::test]
    async fn source_ring_overflow_reports_current_backlog_not_a_fake_underrun() {
        use catplay_carplay::audio::RingBuffer;
        let status = RuntimeStatus::new();
        let reader = status.reader();
        let car = status
            .publisher()
            .car_connected(Dimensions::default(), false);
        let observed = car.begin_audio().unwrap();
        observed.configured(48000, 2);
        let (mut player, mut recorder) = PcmProxyPlayer::pair_with_audio(Some(observed));
        let (mut input, source) = RingBuffer::spsc(256);
        let (destination, _output) = RingBuffer::spsc(2048);
        let capacity = input.capacity(); // page-aligned mmap capacity can exceed 256
        input.write(&vec![7i16; capacity * 3]); // exceed the actual physical ring
        let format = AudioStreamBasicDescription::fill_pcm(48000, 16, 16, 2, false);
        player.init(source, format).unwrap();
        recorder
            .init(destination, format, AudioRecorderControl::default())
            .unwrap();
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        tokio::time::timeout(Duration::from_secs(1), async {
            while reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let doc = reader
            .read_audio_pipeline(Duration::from_secs(60))
            .unwrap()
            .snapshot;
        assert_eq!(doc.source_overflow_samples, (capacity * 2) as u32);
        assert!(doc.transferred_timeline_samples > 0);
        assert_eq!(doc.output_overflow_samples, 0);
        assert!(doc.source_queued_ms <= doc.source_capacity_ms);
        assert!(
            serde_json::to_value(&doc)
                .unwrap()
                .get("underruns")
                .is_none()
        );
        recorder.on_event(AudioRecorderEvent::Stop);
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
        );
    }
    #[tokio::test]
    async fn telemetry_throttle_keeps_exact_cumulative_pcm_timeline() {
        use catplay_carplay::audio::RingBuffer;
        let status = RuntimeStatus::new();
        let reader = status.reader();
        let car = status
            .publisher()
            .car_connected(Dimensions::default(), false);
        let observed = car.begin_audio().unwrap();
        observed.configured(48000, 2);
        let shared = ProxyShared {
            audio_observer: Some(observed),
            ..Default::default()
        };
        let (mut input, source) = RingBuffer::spsc(16384);
        let (destination, mut output) = RingBuffer::spsc(4096);
        input.write(&[1i16; 5000]);
        {
            let mut state = shared.state.lock().unwrap();
            state.source = Some(source);
            state.destination = Some(destination);
            state.control = Some(AudioRecorderControl::default());
            state.playing = true;
            state.recorder_ready = true;
        }
        assert!(shared.synchronize());
        let first = reader
            .read_audio_pipeline(Duration::from_secs(60))
            .unwrap()
            .snapshot;
        assert_eq!(first.transferred_timeline_samples, 4096);
        output.read_commit(2048);
        assert!(shared.synchronize());
        // This transfer occurred, but publishing again within 250ms was suppressed.
        assert_eq!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .transferred_timeline_samples,
            4096
        );
        assert_eq!(shared.state.lock().unwrap().timeline_transferred, 5000);
        input.write(&[2i16; 3000]);
        output.read_commit(2048);
        {
            let mut state = shared.state.lock().unwrap();
            state.last_telemetry_at = Some(Instant::now() - Duration::from_millis(251));
        }
        assert!(shared.synchronize());
        let final_value = reader
            .read_audio_pipeline(Duration::from_secs(60))
            .unwrap()
            .snapshot;
        assert_eq!(
            final_value.transferred_timeline_samples, 8000,
            "published counter includes all suppressed transfers, never double-counted"
        );
        assert!(final_value.transferred_timeline_samples > first.transferred_timeline_samples);
    }
}
