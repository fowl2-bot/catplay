use std::{net::SocketAddr, num::NonZero, time::Duration};

use catplay_tokio::{UdpSession, UdpSocketPeer};
use catplay_util::{Deadline, EventSleeper, notify::Notify};
use log::{debug, warn};

use crate::{
    audio::{AudioCodec, AudioRecorderBox, AudioRecorderControl, AudioRecorderEvent, codec::AudioEncoder},
    cipher::AirPlayStreamEncryption,
    msg::StreamType,
    rtp::{RtpAesCbcDecoder, RtpChaChaDecoder, RtpCipher, record::RtpRecorder},
    rtsp_frame::{RtspError, RtspResult},
};

#[derive(EventSleeper)]
pub struct RtpSessionTx<E: AudioEncoder> {
    recorder: Option<RtpRecorder<E>>,
    #[sleep]
    recorder_notify: Notify,
    #[sleep]
    transmit_deadline: Deadline,
    recorder_sink: Option<AudioRecorderBox<E::Sample>>,
    control: AudioRecorderControl,
    ready: bool,
    stopped: bool,
    applied_pause: Duration,
    recorder_generation: u64,
}

impl<E: AudioEncoder> RtpSessionTx<E> {
    pub fn new(
        encryption: AirPlayStreamEncryption,
        stream_connection_id: u64,
        stream_type: StreamType,
        latency_ms: u64,

        codec: E,
        recoder: AudioRecorderBox<E::Sample>,
        server: bool,
    ) -> RtspResult<Self> {
        let cipher = match encryption {
            AirPlayStreamEncryption::Unconfigured | AirPlayStreamEncryption::None => RtpCipher::None,
            AirPlayStreamEncryption::Aes { key, iv } => RtpCipher::AesCbc(RtpAesCbcDecoder::new(&key, &iv)),
            AirPlayStreamEncryption::ChaCha { shared_secret } => {
                RtpCipher::ChaCha(RtpChaChaDecoder::new(shared_secret, stream_connection_id, server))
            }
        };
        Self::new_with_cipher(cipher, stream_type, latency_ms, codec, recoder)
    }

    fn new_with_cipher(
        cipher: RtpCipher,
        stream_type: StreamType,
        latency_ms: u64,
        codec: E,
        mut recoder: AudioRecorderBox<E::Sample>,
    ) -> RtspResult<Self> {
        const MAX_FRAMES_PER_PACKET_PCM: usize = 352;

        let mut samples_per_packet = (codec.output_type().frames_per_packet as usize * codec.output_type().channels() as usize)
            .try_into()
            .unwrap();
        let frame_size_in_samples: NonZero<usize> = (codec.output_type().channels_per_frame as usize)
            .try_into()
            .unwrap();

        if codec.output_type().format == AudioCodec::LinearPcm {
            samples_per_packet = (MAX_FRAMES_PER_PACKET_PCM * frame_size_in_samples.get())
                .try_into()
                .unwrap();
        }

        let control = AudioRecorderControl::default();
        let format = codec.input_type();
        // RtpRecorder -> owns audio ring consumer side
        let (recorder, ring) = RtpRecorder::new(codec, stream_type, latency_ms, samples_per_packet, frame_size_in_samples, cipher);

        recoder.init(ring, format, control.clone())?;

        Ok(Self {
            recorder: Some(recorder),
            recorder_notify: control.notify.clone(),
            transmit_deadline: Deadline::Never,
            recorder_sink: Some(recoder),
            control,
            ready: false,
            stopped: false,
            applied_pause: Duration::ZERO,
            recorder_generation: 0,
        })
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.control.pause();
            self.transmit_deadline = Deadline::Never;
            if let Some(sink) = self.recorder_sink.as_mut() {
                sink.on_event(AudioRecorderEvent::Stop);
            }
        }
    }

    fn flush_recorder(&mut self, peer: Option<&dyn UdpSocketPeer<Self>>) -> RtspResult<()> {
        self.transmit_deadline = Deadline::Never;
        if self.control.is_failed() && !self.stopped {
            self.stop();
            return Err(RtspError::DisconnectNow);
        }
        let snap = self.control.snapshot();
        if self.stopped || !self.ready {
            return Ok(());
        }
        let discard_on_pause = snap.discard_queued_on_pause;
        let pause_boundary = snap.pause_discard_boundary;
        let generation = snap.generation;
        if generation != self.recorder_generation {
            if let Some(recorder) = self.recorder.as_mut() {
                recorder.discard_pending_transmit();
            }
            self.recorder_generation = generation;
        }
        if !snap.running {
            if discard_on_pause {
                if let Some(recorder) = self.recorder.as_mut() {
                    let delta = snap.paused_total.saturating_sub(self.applied_pause);
                    if !delta.is_zero() {
                        recorder.delay_pacing(delta);
                        self.applied_pause = snap.paused_total;
                    }
                    let consumed = recorder.total_consumed();
                    if let Some(boundary) = pause_boundary {
                        recorder.mark_pause_discard_boundary(boundary);
                    } else {
                        recorder.discard_paused_queued_audio(true);
                    }
                    if recorder.total_consumed() != consumed {
                        if let Some(sink) = self.recorder_sink.as_mut() {
                            sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                        }
                    }
                }
            }
            return Ok(());
        }
        if let (Some(recorder), Some(peer)) = (self.recorder.as_mut(), peer) {
            let delta = snap.paused_total.saturating_sub(self.applied_pause);
            if !delta.is_zero() {
                recorder.delay_pacing(delta);
                self.applied_pause = snap.paused_total;
            }
            let mut consumed = recorder.total_consumed();
            if discard_on_pause {
                if let Some(boundary) = pause_boundary {
                    recorder.mark_pause_discard_boundary(boundary);
                }
                recorder.finish_pause_discard();
                if pause_boundary.is_some() {
                    self.control.clear_pause_discard_boundary_if_generation(generation);
                }
            }
            if recorder.total_consumed() != consumed {
                if let Some(sink) = self.recorder_sink.as_mut() {
                    sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                }
                consumed = recorder.total_consumed();
            }
            // Encode/drain only while the control snapshot is still current.
            loop {
                if self.control.snapshot().generation != generation {
                    recorder.discard_pending_transmit();
                    self.transmit_deadline = Deadline::Never;
                    return Ok(());
                }
                if let Err(err) = recorder.encode_all() {
                    if recorder.total_consumed() != consumed {
                        if let Some(sink) = self.recorder_sink.as_mut() {
                            sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                        }
                    }
                    warn!("RTP recorder crash: {err:?}");
                    return Err(RtspError::DisconnectNow);
                }
                if !recorder.has_pending_transmit() {
                    self.transmit_deadline = Deadline::Never;
                    break;
                }
                match recorder.drain_encoded(&mut |batch| {
                    match self.control.when_running_in_generation(generation, || peer.send_multiple(batch)) {
                        Some(result) => result,
                        None if self.control.is_failed() => Err(RtspError::DisconnectNow),
                        None => Ok(0),
                    }
                }) {
                    Ok(Some(wake_at)) => {
                        self.transmit_deadline = Deadline::new(wake_at);
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if recorder.total_consumed() != consumed {
                            if let Some(sink) = self.recorder_sink.as_mut() {
                                sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                            }
                        }
                        if self.control.is_failed() {
                            self.stop();
                            return Err(RtspError::DisconnectNow);
                        }
                        if self.control.snapshot().generation != generation {
                            recorder.discard_pending_transmit();
                            self.transmit_deadline = Deadline::Never;
                            return Ok(());
                        }
                        warn!("RTP recorder crash: {err:?}");
                        return Err(RtspError::DisconnectNow);
                    }
                }
            }
            if recorder.total_consumed() != consumed {
                if let Some(sink) = self.recorder_sink.as_mut() {
                    sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                }
            }
            if self.control.is_failed() {
                self.stop();
                return Err(RtspError::DisconnectNow);
            }
            if self.control.snapshot().generation != generation {
                recorder.discard_pending_transmit();
                self.transmit_deadline = Deadline::Never;
            }
        }
        Ok(())
    }
}

impl<E: AudioEncoder> UdpSession for RtpSessionTx<E> {
    type Error = RtspError;

    fn on_datagram(&mut self, _data: &mut [u8], _peer: SocketAddr, _sink: &dyn UdpSocketPeer<Self>) -> Result<(), Self::Error> {
        Ok(())
    }

    fn reconcile(&mut self, peer: Option<&dyn UdpSocketPeer<Self>>) -> Result<(), Self::Error> {
        self.flush_recorder(peer)
    }

    fn on_eof(&mut self, error: Option<Self::Error>) {
        debug!("Detected Eof on RTP Tx socket: {error:?}");
        self.stop();
    }

    fn on_connect(&mut self, peer: SocketAddr, _sink: &dyn UdpSocketPeer<Self>) -> Result<(), Self::Error> {
        debug!("Connected to remote {peer}");
        if !self.ready && !self.stopped {
            self.ready = true;
            if let Some(sink) = self.recorder_sink.as_mut() {
                sink.on_event(AudioRecorderEvent::Start);
            }
        }
        Ok(())
    }
}

impl<E: AudioEncoder> Drop for RtpSessionTx<E> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::super::rtp_recorder::tests::{TestEncoder, recorder};
    use super::*;
    use crate::audio::{AudioRecorder, AudioStreamBasicDescription, RingProducer};
    use std::{
        cell::Cell,
        sync::{Arc, Mutex},
        time::Duration,
    };

    struct Peer {
        blocked: Cell<bool>,
        sent: Cell<usize>,
    }

    impl<E: AudioEncoder> UdpSocketPeer<RtpSessionTx<E>> for Peer {
        fn send(&self, _: &[u8]) -> RtspResult<()> {
            unreachable!()
        }

        fn send_multiple(&self, batch: &[&[u8]]) -> RtspResult<usize> {
            if self.blocked.replace(false) {
                return Ok(0);
            }
            self.sent.set(self.sent.get() + batch.len());
            Ok(batch.len())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_transmit_wakes_session_without_new_audio() {
        let (recorder, mut producer) = recorder();
        producer.write(&vec![0; 960]);
        let control = AudioRecorderControl::default();
        control.start();
        let mut session = RtpSessionTx {
            recorder: Some(recorder),
            recorder_notify: control.notify.clone(),
            transmit_deadline: Deadline::Never,
            recorder_sink: None,
            control,
            ready: true,
            stopped: false,
            applied_pause: Duration::ZERO,
            recorder_generation: 0,
        };
        let peer = Peer {
            blocked: Cell::new(true),
            sent: Cell::new(0),
        };
        // Consume start() notification so only the transmit deadline can wake us.
        session.sleep().await;
        session.reconcile(Some(&peer)).unwrap();
        assert!(matches!(session.transmit_deadline, Deadline::SleepUntil(_)));
        assert_eq!(peer.sent.get(), 0);

        let event = tokio::time::timeout(Duration::from_secs(1), session.sleep())
            .await
            .unwrap();
        assert!(event.is_some());
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(peer.sent.get(), 1);
        assert!(matches!(session.transmit_deadline, Deadline::Never));
    }

    #[derive(Default)]
    struct Capture {
        ring: Option<RingProducer<i16>>,
        control: Option<AudioRecorderControl>,
        events: Vec<AudioRecorderEvent>,
    }

    struct Sink(Arc<Mutex<Capture>>);

    impl AudioRecorder for Sink {
        type Sample = i16;

        fn init(&mut self, ring: RingProducer<i16>, _format: AudioStreamBasicDescription, control: AudioRecorderControl) -> RtspResult<()> {
            let mut capture = self.0.lock().unwrap();
            capture.ring = Some(ring);
            capture.control = Some(control);
            Ok(())
        }

        fn on_event(&mut self, event: AudioRecorderEvent) {
            self.0.lock().unwrap().events.push(event);
        }
    }

    fn session<E: AudioEncoder<Sample = i16>>(encoder: E) -> (RtpSessionTx<E>, Arc<Mutex<Capture>>, Peer) {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let session =
            RtpSessionTx::new_with_cipher(RtpCipher::None, StreamType::MainAudio, 32, encoder, Box::new(Sink(capture.clone()))).unwrap();
        (
            session,
            capture,
            Peer {
                blocked: Cell::new(false),
                sent: Cell::new(0),
            },
        )
    }

    #[tokio::test]
    async fn buffered_audio_waits_for_user_start_and_transport() {
        let (mut session, capture, peer) = session(TestEncoder);
        {
            let mut capture = capture.lock().unwrap();
            capture.ring.as_mut().unwrap().write(&[1; 704]);
            capture.control.as_ref().unwrap().added_data_to_ring();
        }
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 0);
        assert_eq!(peer.sent.get(), 0);
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.start();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 0);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 1);
        assert_eq!(
            capture.lock().unwrap().events,
            [AudioRecorderEvent::Start, AudioRecorderEvent::DrainedDataFromRing]
        );

        control.pause();
        capture
            .lock()
            .unwrap()
            .ring
            .as_mut()
            .unwrap()
            .write(&[2; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert!(matches!(session.transmit_deadline, Deadline::Never));
        // Consume all pending notifications; start() alone must wake the session.
        session.sleep().await;
        control.start();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), session.sleep())
                .await
                .unwrap()
                .is_some()
        );
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        session.on_eof(None);
        session.reconcile(Some(&peer)).unwrap();
        drop(session);
        assert_eq!(
            capture
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|event| **event == AudioRecorderEvent::Stop)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn pause_purges_queued_pcm_and_resume_has_no_stale_audio() {
        let (mut session, capture, peer) = session(TestEncoder);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        session.reconcile(Some(&peer)).unwrap();

        // Queue audio, then pause before it is flushed.
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
        control.added_data_to_ring();
        control.pause();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);

        // New data arriving while paused must also be discarded, not sent on resume.
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[2; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        assert_eq!(peer.sent.get(), 0);

        control.start();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(peer.sent.get(), 0);

        capture.lock().unwrap().ring.as_mut().unwrap().write(&[3; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 2112);
        assert_eq!(peer.sent.get(), 1);
    }

    #[tokio::test]
    async fn live_capture_discard_preserves_fresh_post_resume_pcm_before_reconcile() {
        let (mut session, capture, peer) = session(TestEncoder);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        session.reconcile(Some(&peer)).unwrap();

        capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
        control.added_data_to_ring();
        control.pause();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);

        // Stale data arriving while still paused is also discarded.
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[2; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        assert_eq!(peer.sent.get(), 0);

        // Resume, then commit fresh capture before transport reconciliation.
        control.start();
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[7; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 2112);
        assert_eq!(peer.sent.get(), 1);
        assert!(capture
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|event| *event == AudioRecorderEvent::DrainedDataFromRing));
    }

    #[tokio::test]
    async fn live_capture_fast_pause_resume_without_intervening_reconcile_discards_stale_only() {
        let (mut session, capture, peer) = session(TestEncoder);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        session.reconcile(Some(&peer)).unwrap();

        capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
        control.added_data_to_ring();

        // Fast pause/resume with no reconcile in between. Capture boundary at the
        // actual pause point, as CaptureGate.pause() does under the producer gate.
        let pause_boundary = {
            let mut capture = capture.lock().unwrap();
            let stat = capture.ring.as_mut().unwrap().stat();
            stat.consumed.saturating_add(stat.readable)
        };
        control.pause();
        control.mark_pause_discard_boundary(pause_boundary);
        control.start();

        // Fresh post-resume data arrives before transport reconciliation.
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[7; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();

        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        assert_eq!(peer.sent.get(), 1);
        assert!(capture
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|event| *event == AudioRecorderEvent::DrainedDataFromRing));
    }

    #[test]
    fn live_capture_fast_pause_resume_during_drain_ack_discards_stale_pending_packets() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        struct BarrierPeer {
            sent: Cell<usize>,
            barrier: Arc<std::sync::Barrier>,
            fired: AtomicBool,
        }

        impl<E: AudioEncoder> UdpSocketPeer<RtpSessionTx<E>> for BarrierPeer {
            fn send(&self, _: &[u8]) -> RtspResult<()> {
                unreachable!()
            }

            fn send_multiple(&self, batch: &[&[u8]]) -> RtspResult<usize> {
                if !self.fired.swap(true, AtomicOrdering::SeqCst) {
                    self.barrier.wait();
                    return Ok(0);
                }
                self.sent.set(self.sent.get() + batch.len());
                Ok(batch.len())
            }
        }

        let capture = Arc::new(Mutex::new(Capture::default()));
        let mut session = RtpSessionTx::new_with_cipher(
            RtpCipher::None,
            StreamType::MainAudio,
            32,
            TestEncoder,
            Box::new(Sink(capture.clone())),
        )
        .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let peer = BarrierPeer {
            sent: Cell::new(0),
            barrier: barrier.clone(),
            fired: AtomicBool::new(false),
        };
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        session.reconcile(Some(&peer)).unwrap();

        capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
        control.added_data_to_ring();

        let pauser_capture = capture.clone();
        let pauser_control = control.clone();
        let pauser = std::thread::spawn(move || {
            barrier.wait();
            let boundary = {
                let mut cap = pauser_capture.lock().unwrap();
                let stat = cap.ring.as_mut().unwrap().stat();
                stat.consumed.saturating_add(stat.readable)
            };
            pauser_control.pause_with_discard_boundary(boundary);
            pauser_control.start();
            pauser_capture
                .lock()
                .unwrap()
                .ring
                .as_mut()
                .unwrap()
                .write(&[7; 704]);
            pauser_control.added_data_to_ring();
        });

        session.reconcile(Some(&peer)).unwrap();
        pauser.join().unwrap();

        // Either the stale packet was blocked by generation check or dropped as stale epoch.
        // Fresh post-resume data must remain available for a clean reconcile.
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        assert_eq!(peer.sent.get(), 1);
    }

    #[tokio::test]
    async fn live_capture_fast_pause_resume_discards_stale_pending_packets() {
        let (mut session, capture, peer) = session(TestEncoder);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        session.reconcile(Some(&peer)).unwrap();

        // Encode stale packet but keep it pending in the transmit queue.
        peer.blocked.set(true);
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(peer.sent.get(), 0);
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);

        // Fast pause/resume with no reconcile in between.
        let pause_boundary = {
            let mut capture = capture.lock().unwrap();
            let stat = capture.ring.as_mut().unwrap().stat();
            stat.consumed.saturating_add(stat.readable)
        };
        control.pause();
        control.mark_pause_discard_boundary(pause_boundary);
        control.start();

        capture.lock().unwrap().ring.as_mut().unwrap().write(&[7; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();

        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        assert_eq!(peer.sent.get(), 1);
    }

    #[tokio::test]
    async fn explicit_write_notification_wakes_encoder_and_gaps_notify_drain() {
        let (mut session, capture, peer) = session(TestEncoder);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.start();
        session.sleep().await;
        session.reconcile(Some(&peer)).unwrap();
        capture
            .lock()
            .unwrap()
            .ring
            .as_mut()
            .unwrap()
            .advance_timeline(100);
        control.added_data_to_ring();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), session.sleep())
                .await
                .unwrap()
                .is_some()
        );
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);
        assert_eq!(
            capture.lock().unwrap().events,
            [AudioRecorderEvent::Start, AudioRecorderEvent::DrainedDataFromRing]
        );
    }

    #[tokio::test]
    async fn idle_backend_failure_wakes_and_terminates_transport() {
        let (mut session, capture, peer) = session(TestEncoder);
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.start();
        session.sleep().await;
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(peer.sent.get(), 0);
        control.fail();
        control.start(); // A late start cannot resurrect a failed recorder.
        assert!(!control.is_running());
        assert!(tokio::time::timeout(Duration::from_secs(1), session.sleep()).await.unwrap().is_some());
        assert!(session.reconcile(Some(&peer)).is_err());
        assert!(session.stopped);
        assert_eq!(capture.lock().unwrap().events, [AudioRecorderEvent::Start, AudioRecorderEvent::Stop]);
    }

    struct FailedEncoder;

    impl AudioEncoder for FailedEncoder {
        type Sample = i16;
        type Error = std::io::Error;

        fn input_type(&self) -> AudioStreamBasicDescription {
            TestEncoder.input_type()
        }
        fn output_type(&self) -> AudioStreamBasicDescription {
            TestEncoder.output_type()
        }
        fn encode(&mut self, _samples: &[i16], _output: &mut [u8]) -> Result<(usize, usize), Self::Error> {
            Err(std::io::Error::other("test codec failure"))
        }
    }

    #[test]
    fn codec_error_still_notifies_freed_capacity() {
        let (mut session, capture, peer) = session(FailedEncoder);
        session
            .on_connect("127.0.0.1:1234".parse().unwrap(), &peer)
            .unwrap();
        {
            let mut capture = capture.lock().unwrap();
            capture.ring.as_mut().unwrap().write(&[1; 704]);
            capture.control.as_ref().unwrap().start();
        }
        assert!(session.reconcile(Some(&peer)).is_err());
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(
            capture.lock().unwrap().events,
            [AudioRecorderEvent::Start, AudioRecorderEvent::DrainedDataFromRing]
        );
    }
}
