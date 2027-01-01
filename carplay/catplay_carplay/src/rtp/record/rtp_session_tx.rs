use std::{net::SocketAddr, num::NonZero, time::{Duration, Instant}};

use catplay_tokio::{UdpSession, UdpSocketPeer};
use catplay_util::{Deadline, EventSleeper, notify::Notify};
use log::{debug, info, warn};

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
        })
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            // A stopped session never transmits again. Publish the consumer's
            // written boundary so a discard-on-pause source is not failed by
            // an unbounded pause; generic sources ignore the boundary.
            match self.recorder.as_mut() {
                Some(recorder) => self.control.pause_at_boundary(recorder.written_boundary()),
                None => self.control.pause(),
            }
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
        if self.stopped || !self.ready {
            return Ok(());
        }
        let snapshot = self.control.playback_state();
        if let Some(recorder) = self.recorder.as_mut() {
            // Apply/acknowledge only the exact snapshot under the control lock.
            // Sink events happen after unlock and can trigger a new generation.
            let consumed = recorder.total_consumed();
            let now = Instant::now();
            let applied = self.control.reconcile_snapshot(snapshot, || {
                recorder.configure_backlog_trim(snapshot.backlog_trim);
                if snapshot.running || snapshot.discard_on_pause {
                    let delta = snapshot.paused_total.saturating_sub(self.applied_pause);
                    if !delta.is_zero() {
                        recorder.delay_pacing(delta);
                        self.applied_pause = snapshot.paused_total;
                    }
                }
                if snapshot.discard_on_pause {
                    if let Some(boundary) = snapshot.pause_boundary {
                        recorder.mark_pause_discard_boundary(boundary);
                    } else if !snapshot.running {
                        recorder.discard_paused_queued_audio(true);
                    }
                    if snapshot.running {
                        recorder.finish_pause_discard();
                    }
                }
                if snapshot.running {
                    recorder.trim_backlog(now)
                } else {
                    recorder.reset_trim_state();
                    None
                }
            });
            let Some(trimmed) = applied else {
                return Ok(());
            };
            if let Some(report) = trimmed {
                self.control.add_trimmed_samples(report.trimmed);
                info!(
                    "RTP music backlog trim: trimmed_ms={} standing_ms={} target_ms={} total_trimmed_samples={} trims={}",
                    recorder.samples_to_ms(report.trimmed),
                    recorder.samples_to_ms(report.standing),
                    snapshot.backlog_trim.map(|trim| trim.target.as_millis()).unwrap_or(0),
                    report.total_trimmed,
                    report.events
                );
            }
            if recorder.total_consumed() != consumed {
                if let Some(sink) = self.recorder_sink.as_mut() {
                    sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                }
            }
            if !snapshot.running {
                return Ok(());
            }
            let Some(peer) = peer else { return Ok(()); };
            let consumed = recorder.total_consumed();
            let result = recorder.flush_for_epoch(&self.control, snapshot.generation, snapshot.discard_on_pause, &mut |batch| {
                match self.control.when_running(snapshot.generation, || peer.send_multiple(batch)) {
                    Some(result) => result,
                    None if self.control.is_failed() => Err(RtspError::DisconnectNow),
                    None => Ok(0),
                }
            });
            if recorder.total_consumed() != consumed {
                if let Some(sink) = self.recorder_sink.as_mut() {
                    sink.on_event(AudioRecorderEvent::DrainedDataFromRing);
                }
            }
            if self.control.is_failed() {
                self.stop();
                return Err(RtspError::DisconnectNow);
            }
            match result {
                Ok(wake_at) => {
                    self.transmit_deadline = wake_at.map(Deadline::new).unwrap_or(Deadline::Never);
                }
                Err(err) => {
                    warn!("RTP recorder crash: {err:?}");
                    return Err(RtspError::DisconnectNow);
                }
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
    use crate::audio::{AudioRecorder, AudioStreamBasicDescription, BacklogTrim, RingProducer};
    use crate::rtp::RTP_HEADER_SIZE;
    use std::{
        cell::{Cell, RefCell},
        sync::{Arc, Mutex},
        time::Duration,
    };

    struct Peer {
        blocked: Cell<bool>,
        sent: Cell<usize>,
        packets: RefCell<Vec<Vec<u8>>>,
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
            self.packets.borrow_mut().extend(batch.iter().map(|packet| packet.to_vec()));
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
        };
        let peer = Peer {
            blocked: Cell::new(true),
            sent: Cell::new(0),
            packets: RefCell::new(Vec::new()),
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
        on_drain: Option<Box<dyn FnOnce(&mut Capture) + Send>>,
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
            let mut capture = self.0.lock().unwrap();
            capture.events.push(event);
            if event == AudioRecorderEvent::DrainedDataFromRing {
                if let Some(hook) = capture.on_drain.take() { hook(&mut capture); }
            }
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
            packets: RefCell::new(Vec::new()),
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
        control.pause_at_boundary(704);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);

        // New data arriving while paused must also be discarded, not sent on resume.
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[2; 704]);
        control.pause_at_boundary(1408);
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
        control.pause_at_boundary(704);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);

        // Stale data arriving while still paused is also discarded.
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[2; 704]);
        control.pause_at_boundary(1408);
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
        control.pause_at_boundary(pause_boundary);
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
        control.pause_at_boundary(pause_boundary);
        control.start();

        capture.lock().unwrap().ring.as_mut().unwrap().write(&[7; 704]);
        control.added_data_to_ring();
        session.reconcile(Some(&peer)).unwrap();

        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
        assert_eq!(peer.sent.get(), 1);
    }

    #[tokio::test]
    async fn pause_resume_during_discard_notification_cannot_encode_new_epoch() {
        let (mut session, capture, peer) = session(TestEncoder);
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        {
            let mut capture = capture.lock().unwrap();
            let ring = capture.ring.as_mut().unwrap();
            ring.write(&[1; 704]);
            control.pause_at_boundary(ring.stat().written);
            control.start();
            ring.write(&[2; 704]);
            capture.on_drain = Some(Box::new(|capture| {
                let control = capture.control.as_ref().unwrap();
                let ring = capture.ring.as_mut().unwrap();
                // A second pause happens after the first boundary was applied,
                // before that reconciliation is allowed to encode/send.
                control.pause_at_boundary(ring.stat().written);
                control.start();
                ring.write(&[3; 704]);
                control.added_data_to_ring();
            }));
        }
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 2112);
        assert_eq!(peer.sent.get(), 1);
    }

    #[test]
    fn stale_snapshot_cannot_ack_new_boundary_or_authorize_send() {
        let control = AudioRecorderControl::default();
        control.set_discard_queued_on_pause(true);
        control.start();
        control.pause_at_boundary(100);
        control.start();
        let old = control.playback_state();
        control.pause_at_boundary(200);
        control.start();
        assert!(control.reconcile_snapshot(old, || panic!("stale discard")).is_none());
        assert!(control.when_running(old.generation, || panic!("stale send")).is_none());
        let current = control.playback_state();
        assert_eq!(current.pause_boundary, Some(200));
        assert!(control.reconcile_snapshot(current, || ()).is_some());
        assert_eq!(control.playback_state().pause_boundary, None);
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

    type EncodeHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    // Deliberately stateful/reentrant: marks the current and previous packet's
    // PCM. A pause inside encode must neither deadlock nor leak codec history.
    struct HistoryEncoder {
        hook: EncodeHook,
        previous: u8,
    }

    impl AudioEncoder for HistoryEncoder {
        type Error = std::convert::Infallible;
        type Sample = i16;

        fn input_type(&self) -> AudioStreamBasicDescription { TestEncoder.input_type() }
        fn output_type(&self) -> AudioStreamBasicDescription { TestEncoder.output_type() }

        fn reset_after_discontinuity(&mut self) -> Result<bool, Self::Error> {
            self.previous = 0;
            Ok(true)
        }

        fn encode(&mut self, samples: &[i16], output: &mut [u8]) -> Result<(usize, usize), Self::Error> {
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook { hook(); }
            output[0] = samples[0] as u8;
            output[1] = self.previous;
            self.previous = output[0];
            Ok((2, samples.len()))
        }
    }

    fn assert_wire(peer: &Peer, seq: u16, ts: u32, payload: &[u8]) {
        let packets = peer.packets.borrow();
        assert_eq!(packets.len(), 1);
        let packet = &packets[0];
        assert_eq!(u16::from_be_bytes(packet[2..4].try_into().unwrap()), seq);
        assert_eq!(u32::from_be_bytes(packet[4..8].try_into().unwrap()), ts);
        assert_eq!(&packet[12..], payload);
    }

    #[test]
    fn pause_during_codec_does_not_consume_fresh_pcm_or_leak_codec_history() {
        // Execute with a watchdog: an accidental lock around the arbitrary
        // encoder would deadlock this reentrant interleaving.
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let hook: EncodeHook = Arc::new(Mutex::new(None));
            let (mut session, capture, peer) = session(HistoryEncoder { hook: hook.clone(), previous: 0 });
            session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
            let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
            control.set_discard_queued_on_pause(true);
            control.start();
            capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
            let producer = capture.clone();
            *hook.lock().unwrap() = Some(Box::new(move || {
                // These calls are intentionally reentrant into recorder control.
                assert!(control.is_running());
                control.pause_at_boundary(704);
                control.start();
                producer.lock().unwrap().ring.as_mut().unwrap().write(&[7; 704]);
                control.added_data_to_ring();
            }));
            session.reconcile(Some(&peer)).unwrap();
            assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
            assert_eq!(peer.sent.get(), 0);
            session.reconcile(Some(&peer)).unwrap();
            assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 1408);
            assert_wire(&peer, 1, 352, &[7, 0]);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("codec must not hold the control lock");
        worker.join().unwrap();
    }

    #[test]
    fn generic_backpressure_pause_resume_preserves_encoded_payload() {
        let (mut session, capture, peer) = session(HistoryEncoder {
            hook: Arc::new(Mutex::new(None)), previous: 0,
        });
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.start();
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[13; 704]);
        peer.blocked.set(true);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 704);
        assert_eq!(peer.sent.get(), 0);
        control.pause();
        session.reconcile(Some(&peer)).unwrap();
        control.start();
        session.reconcile(Some(&peer)).unwrap();
        assert_wire(&peer, 0, 0, &[13, 0]);
    }

    #[test]
    fn boundaryless_live_pause_fails_closed() {
        let (mut session, capture, peer) = session(TestEncoder);
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[1; 704]);
        control.pause();
        control.start();
        assert!(control.is_failed());
        assert!(session.reconcile(Some(&peer)).is_err());
        assert_eq!(peer.sent.get(), 0);
    }

    #[test]
    fn live_gap_never_advances_into_future_pcm() {
        let (mut session, capture, peer) = session(HistoryEncoder {
            hook: Arc::new(Mutex::new(None)), previous: 0,
        });
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        capture.lock().unwrap().ring.as_mut().unwrap().advance_timeline(100);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 100);
        capture.lock().unwrap().ring.as_mut().unwrap().write(&[7; 704]);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 804);
        assert_wire(&peer, 0, 50, &[7, 0]);
    }

    #[test]
    fn live_gap_between_partial_packet_and_fresh_packet_preserves_fresh_pcm() {
        let (mut session, capture, peer) = session(HistoryEncoder {
            hook: Arc::new(Mutex::new(None)), previous: 0,
        });
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.start();
        {
            let mut capture = capture.lock().unwrap();
            let ring = capture.ring.as_mut().unwrap();
            ring.write(&[1; 40]);
            ring.advance_timeline(100);
            ring.write(&[7; 704]);
        }
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().total_consumed(), 844);
        assert_wire(&peer, 0, 70, &[7, 0]);
    }

    #[test]
    fn asynchronous_failure_request_does_not_acquire_control_lock() {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let control = AudioRecorderControl::default();
            control.start();
            let snapshot = control.playback_state();
            assert!(control.when_running(snapshot.generation, || control.fail_from_callback()).is_some());
            assert!(control.is_failed());
            assert!(!control.is_running());
            assert!(control.when_running(snapshot.generation, || panic!("authorized after failure")).is_none());
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("callback failure must not lock");
        worker.join().unwrap();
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

    // Records the first sample of every encoded packet so tests can see the
    // handoff ramp and tell stale from fresh PCM on the wire.
    #[derive(Clone, Default)]
    struct FirstSampleEncoder(Arc<Mutex<Vec<i16>>>);

    impl AudioEncoder for FirstSampleEncoder {
        type Error = std::convert::Infallible;
        type Sample = i16;

        fn input_type(&self) -> AudioStreamBasicDescription { AudioStreamBasicDescription::fill_pcm(44_100, 16, 16, 2, false) }
        fn output_type(&self) -> AudioStreamBasicDescription { self.input_type() }
        fn reset_after_discontinuity(&mut self) -> Result<bool, Self::Error> { Ok(true) }

        fn encode(&mut self, samples: &[i16], output: &mut [u8]) -> Result<(usize, usize), Self::Error> {
            self.0.lock().unwrap().push(samples[0]);
            output[..2].copy_from_slice(&samples[samples.len() / 2].to_le_bytes());
            Ok((2, samples.len()))
        }
    }

    const PCM_PACKET: usize = 704;

    fn adaptive_policy() -> BacklogTrim {
        BacklogTrim::with_adaptive(
            Duration::from_millis(100),
            crate::audio::AdaptiveBounds { min: Duration::from_millis(60), max: Duration::from_millis(400) },
        )
    }

    fn adaptive_session() -> (RtpSessionTx<FirstSampleEncoder>, Arc<Mutex<Capture>>, Peer, AudioRecorderControl, Arc<Mutex<Vec<i16>>>) {
        let encoder = FirstSampleEncoder::default();
        let firsts = encoder.0.clone();
        let (mut session, capture, peer) = session(encoder);
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.set_backlog_trim(Some(adaptive_policy()));
        (session, capture, peer, control, firsts)
    }

    fn write(capture: &Arc<Mutex<Capture>>, control: &AudioRecorderControl, value: i16, samples: usize) -> usize {
        let mut capture = capture.lock().unwrap();
        let ring = capture.ring.as_mut().unwrap();
        ring.write(&vec![value; samples]);
        let written = ring.stat().written;
        drop(capture);
        control.added_data_to_ring();
        written
    }

    /// Music is paced in real time: keep reconciling until `count` packets
    /// went out (bounded, so a stuck pacer fails the test).
    fn reconcile_until_sent(session: &mut RtpSessionTx<FirstSampleEncoder>, peer: &Peer, count: usize) {
        for _ in 0..100 {
            session.reconcile(Some(peer)).unwrap();
            if peer.sent.get() >= count {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("sent {} of {count}", peer.sent.get());
    }

    #[tokio::test]
    async fn rapid_call_to_media_handoff_ramps_fresh_media_and_drops_stale() {
        let (mut session, capture, peer, control, firsts) = adaptive_session();
        control.start();
        write(&capture, &control, 5000, PCM_PACKET);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(peer.sent.get(), 1);
        assert_eq!(*firsts.lock().unwrap(), [5000], "first media is not an interruption");

        // A call interrupts: media queued behind the pause boundary is stale.
        let boundary = write(&capture, &control, 7000, 3 * PCM_PACKET);
        control.pause_at_boundary(boundary);
        // Rapid handoff back to media with no reconcile while paused.
        control.start();
        write(&capture, &control, 1000, 2 * PCM_PACKET);
        reconcile_until_sent(&mut session, &peer, 3);
        let firsts = firsts.lock().unwrap().clone();
        assert_eq!(firsts, [5000, 0, 1000], "ramp once from silence; no stale 7000 packet");
        let packets = peer.packets.borrow();
        let mid = |packet: &Vec<u8>| i16::from_le_bytes([packet[RTP_HEADER_SIZE], packet[RTP_HEADER_SIZE + 1]]);
        // 5 ms at 44.1 kHz is 220 frames: frame 176 of the 352-frame packet
        // is still ramping, the next packet is untouched.
        assert_eq!(mid(&packets[1]), 800);
        assert_eq!(mid(&packets[2]), 1000, "ramp stays bounded inside the first packet");
        assert_eq!(session.recorder.as_mut().unwrap().adaptive_target(), Some(Duration::from_millis(100)));
        assert_eq!(control.trimmed_samples(), 0);
    }

    #[tokio::test]
    async fn pause_restart_race_is_not_starvation_and_late_reconfigure_fails_closed() {
        let (mut session, capture, peer, control, _firsts) = adaptive_session();
        control.start();
        for _ in 0..3 {
            write(&capture, &control, 1, PCM_PACKET);
            session.reconcile(Some(&peer)).unwrap();
        }
        // The output drained while running; an ordinary pause follows.
        let boundary = capture.lock().unwrap().ring.as_mut().unwrap().stat().written;
        control.pause_at_boundary(boundary);
        session.reconcile(Some(&peer)).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        control.start();
        write(&capture, &control, 1, PCM_PACKET);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(session.recorder.as_mut().unwrap().adaptive_target(), Some(Duration::from_millis(100)));

        // Reconfiguring after start fails the session closed; nothing more is sent.
        let sent = peer.sent.get();
        control.set_backlog_trim(Some(BacklogTrim::with_target(Duration::from_millis(80))));
        write(&capture, &control, 1, PCM_PACKET);
        assert!(session.reconcile(Some(&peer)).is_err());
        assert_eq!(peer.sent.get(), sent);
        assert_eq!(control.backlog_trim(), Some(adaptive_policy()));
    }

    #[tokio::test]
    async fn real_running_starvation_raises_target_through_session() {
        let (mut session, capture, peer, control, _firsts) = adaptive_session();
        control.start();
        write(&capture, &control, 1, PCM_PACKET);
        reconcile_until_sent(&mut session, &peer, 1);
        // The source starves while running: the next 8 ms packet arrives
        // about 50 ms later, so it goes out >= 42 ms past its deadline.
        std::thread::sleep(Duration::from_millis(50));
        write(&capture, &control, 1, PCM_PACKET);
        reconcile_until_sent(&mut session, &peer, 2);
        // The owner observes the measured lateness on its next pass.
        write(&capture, &control, 1, PCM_PACKET);
        session.reconcile(Some(&peer)).unwrap();
        let target = session.recorder.as_mut().unwrap().adaptive_target().unwrap();
        // Raised by the measured gap, at most doubled.
        assert!(target >= Duration::from_millis(140) && target <= Duration::from_millis(200), "{target:?}");
    }

    #[tokio::test]
    async fn fixed_mode_session_has_no_adaptive_state_or_ramp() {
        let encoder = FirstSampleEncoder::default();
        let firsts = encoder.0.clone();
        let (mut session, capture, peer) = session(encoder);
        session.on_connect("127.0.0.1:1234".parse().unwrap(), &peer).unwrap();
        let control = capture.lock().unwrap().control.as_ref().unwrap().clone();
        control.set_discard_queued_on_pause(true);
        control.set_backlog_trim(Some(BacklogTrim::with_target(Duration::from_millis(100))));
        control.start();
        write(&capture, &control, 3000, PCM_PACKET);
        session.reconcile(Some(&peer)).unwrap();
        let boundary = write(&capture, &control, 7000, PCM_PACKET);
        control.pause_at_boundary(boundary);
        control.start();
        write(&capture, &control, 1000, PCM_PACKET);
        session.reconcile(Some(&peer)).unwrap();
        assert_eq!(*firsts.lock().unwrap(), [3000, 1000]);
        assert_eq!(session.recorder.as_mut().unwrap().adaptive_target(), None);
    }
}
