use std::{net::SocketAddr, sync::Arc, time::Duration};

use catplay_tokio::{UdpSession, UdpSocketPeer};
use catplay_util::{Deadline, EventSleeper};
use log::debug;

use crate::{
    audio::{AudioPlayerBox, AudioPlayerEvent, codec::AudioDecoder},
    cipher::AirPlayStreamEncryption,
    rtp::{AsRtpPacket, RtpAesCbcDecoder, RtpChaChaDecoder, RtpCipher, play::RtpPlayer},
    rtsp_frame::{RtspError, RtspResult},
};

use super::rtp_player::{PlaybackClock, SystemClock};

#[derive(EventSleeper)]
pub struct RtpSession<C: AudioDecoder> {
    codec: RtpCipher,

    player: Option<RtpPlayer<C>>,
    sink: Option<AudioPlayerBox<C::Sample>>,
    clock: Arc<dyn PlaybackClock>,
    playing: bool,
    anchored: bool,
    stopped: bool,
    #[sleep]
    start_deadline: Deadline,
}

impl<C: AudioDecoder> RtpSession<C> {
    pub fn new(
        encryption: AirPlayStreamEncryption,
        stream_connection_id: u64,
        latency_ms: Duration,
        codec: C,

        sink: AudioPlayerBox<C::Sample>,
        server: bool,
    ) -> RtspResult<Self> {
        let cipher = match encryption {
            AirPlayStreamEncryption::Unconfigured | AirPlayStreamEncryption::None => RtpCipher::None,
            AirPlayStreamEncryption::Aes { key, iv } => RtpCipher::AesCbc(RtpAesCbcDecoder::new(&key, &iv)),
            AirPlayStreamEncryption::ChaCha { shared_secret } => {
                RtpCipher::ChaCha(RtpChaChaDecoder::new(shared_secret, stream_connection_id, server))
            }
        };
        Self::new_with_cipher(cipher, latency_ms, codec, sink)
    }

    fn new_with_cipher(cipher: RtpCipher, latency_ms: Duration, codec: C, sink: AudioPlayerBox<C::Sample>) -> RtspResult<Self> {
        Self::new_with_clock(cipher, latency_ms, codec, sink, Arc::new(SystemClock))
    }

    pub(super) fn new_with_clock(
        cipher: RtpCipher,
        latency_ms: Duration,
        codec: C,
        mut sink: AudioPlayerBox<C::Sample>,
        clock: Arc<dyn PlaybackClock>,
    ) -> RtspResult<Self> {
        let format = codec.output_type();
        let sample_rate = format.sample_rate as usize;
        let frame_size_in_samples: usize = codec.output_type().channels_per_frame as _;

        // RtpPlayer -> feeds audio ring as producer
        let (player, ring) = RtpPlayer::new_with_clock(
            codec,
            sample_rate.try_into().unwrap(),
            frame_size_in_samples.try_into().unwrap(),
            latency_ms,
            clock.clone(),
        );
        sink.init(ring, format)?;

        let mut me = Self {
            codec: cipher,
            player: Some(player),
            sink: Some(sink),
            clock,
            playing: false,
            anchored: false,
            stopped: false,
            start_deadline: Deadline::Never,
        };

        me.start_playback_if_ready();
        Ok(me)
    }

    fn start_playback_if_ready(&mut self) {
        if self.stopped || self.playing {
            self.start_deadline = Deadline::Never;
            return;
        }
        let deadline = self
            .player
            .as_ref()
            .and_then(|player| player.start_deadline());
        match deadline {
            Some(at) if self.clock.now() >= at => {
                self.playing = true;
                self.start_deadline = Deadline::Never;
                if let Some(sink) = self.sink.as_mut() {
                    sink.on_event(AudioPlayerEvent::Start);
                }
            }
            Some(at) => self.start_deadline = Deadline::new(at),
            None => self.start_deadline = Deadline::Never,
        }
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.start_deadline = Deadline::Never;
            if let Some(sink) = self.sink.as_mut() {
                sink.on_event(AudioPlayerEvent::Stop);
            }
        }
    }

    pub fn player_stats(&mut self) -> Option<super::rtp_player::RtpPlayerStats> {
        self.player.as_mut().map(|p| p.stats())
    }

    pub(super) fn on_recv(&mut self, data: &mut [u8]) -> RtspResult<()> {
        if self.stopped {
            return Ok(());
        }
        if !self.anchored {
            self.anchored = true;
            if let Some(sink) = self.sink.as_mut() {
                sink.on_event(AudioPlayerEvent::Anchor);
            }
        }
        // TODO: detect player `read_head` stall, rewind and restart
        // TODO: timeout when there are no incoming packets for too long

        let packet = self.codec.decode(data)?;
        debug!("New RTP packet: {:?}", packet.header());

        if let Some(player) = self.player.as_mut() {
            let written = player.total_written();
            player.push(&packet);
            if player.total_written() != written {
                if let Some(sink) = self.sink.as_mut() {
                    sink.on_event(AudioPlayerEvent::AddedDataToRing);
                }
            }
        }
        self.start_playback_if_ready();

        Ok(())
    }
}

impl<C: AudioDecoder> UdpSession for RtpSession<C> {
    type Error = RtspError;

    fn on_datagram(&mut self, data: &mut [u8], _peer: SocketAddr, _sink: &dyn UdpSocketPeer<Self>) -> Result<(), Self::Error> {
        self.on_recv(data)
    }

    fn on_eof(&mut self, error: Option<Self::Error>) {
        debug!("Detected Eof on RTP socket: {error:?}");
        self.stop();
    }

    fn reconcile(&mut self, _peer: Option<&dyn UdpSocketPeer<Self>>) -> RtspResult<()> {
        self.start_playback_if_ready();
        Ok(())
    }

    fn on_connect(&mut self, peer: SocketAddr, _sink: &dyn UdpSocketPeer<Self>) -> Result<(), Self::Error> {
        debug!("Connected to remote {peer}");
        Ok(())
    }
}

impl<C: AudioDecoder> Drop for RtpSession<C> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::{AudioPlayer, AudioPlayerEvent, AudioStreamBasicDescription, RingConsumer},
        rtp::RtpHeader,
    };
    use std::{
        convert::Infallible,
        sync::{Arc, Mutex},
    };

    struct Decoder;

    impl AudioDecoder for Decoder {
        type Error = Infallible;
        type Sample = i16;

        fn output_type(&self) -> AudioStreamBasicDescription {
            AudioStreamBasicDescription::fill_pcm(48_000, 16, 16, 1, false)
        }

        fn decode(&mut self, data: &[u8], output: &mut [i16]) -> Result<(usize, usize), Infallible> {
            for (dst, src) in output.iter_mut().zip(data) {
                *dst = *src as i16;
            }
            Ok((data.len(), data.len()))
        }
    }

    #[derive(Default)]
    struct Playback {
        ring: Option<RingConsumer<i16>>,
        events: Vec<AudioPlayerEvent>,
    }

    struct Player(Arc<Mutex<Playback>>);

    impl AudioPlayer for Player {
        type Sample = i16;

        fn init(&mut self, ring: RingConsumer<i16>, _format: AudioStreamBasicDescription) -> RtspResult<()> {
            self.0.lock().unwrap().ring = Some(ring);
            Ok(())
        }

        fn on_event(&mut self, event: AudioPlayerEvent) {
            self.0.lock().unwrap().events.push(event);
        }
    }

    #[tokio::test]
    async fn player_stats_capture_pacing_gate_and_ring_occupancy() {
        let playback = Arc::new(Mutex::new(Playback::default()));
        let mut session = RtpSession::new_with_cipher(
            RtpCipher::None,
            Duration::from_millis(20),
            Decoder,
            Box::new(Player(playback.clone())),
        )
        .unwrap();
        // Before any decode there is no start/deadline.
        let stats = session.player_stats().unwrap();
        assert_eq!(stats.buffer_ms, 20);
        assert!(!stats.started);
        assert_eq!(stats.decoded_packets, 0);
        assert_eq!(stats.first_decode_ms, None);

        let header = RtpHeader::from_buf(&[0x80, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let mut packet = header.to_buf().to_vec();
        packet.extend_from_slice(&[1, 2, 3, 4]);
        session.on_recv(&mut packet).unwrap();

        let stats = session.player_stats().unwrap();
        assert!(stats.started);
        assert_eq!(stats.decoded_packets, 1);
        assert_eq!(stats.decoded_samples_total, 4);
        assert!(stats.first_decode_ms.is_some());
        assert!(stats.start_deadline_ms.is_some());
        assert!(stats.first_ring_write_ms.is_some());
        let ring = stats.ring.unwrap();
        assert_eq!(ring.written, 4);
        assert_eq!(ring.readable, 4);
        assert!(ring.capacity >= 4);
        assert_eq!(ring.overflow, 0);
    }

    #[tokio::test]
    async fn latency_wakes_player_without_another_datagram() {
        let playback = Arc::new(Mutex::new(Playback::default()));
        let mut session = RtpSession::new_with_cipher(
            RtpCipher::None,
            Duration::from_millis(20),
            Decoder,
            Box::new(Player(playback.clone())),
        )
        .unwrap();
        assert!(matches!(session.start_deadline, Deadline::Never));
        assert!(playback.lock().unwrap().events.is_empty());
        // Even an invalid first datagram anchors the session. It neither
        // starts playback nor schedules Start without decoded audio.
        assert!(session.on_recv(&mut []).is_err());
        assert_eq!(playback.lock().unwrap().events, [AudioPlayerEvent::Anchor]);
        assert!(matches!(session.start_deadline, Deadline::Never));
        assert!(session.on_recv(&mut []).is_err());
        assert_eq!(playback.lock().unwrap().events, [AudioPlayerEvent::Anchor]);
        let header = RtpHeader::from_buf(&[0x80, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let mut packet = header.to_buf().to_vec();
        packet.extend_from_slice(&[1, 2, 3, 4]);
        session.on_recv(&mut packet).unwrap();
        assert_eq!(
            playback.lock().unwrap().events,
            [AudioPlayerEvent::Anchor, AudioPlayerEvent::AddedDataToRing]
        );
        assert_eq!(
            playback
                .lock()
                .unwrap()
                .ring
                .as_mut()
                .unwrap()
                .stat()
                .consumed,
            0
        );

        assert!(
            tokio::time::timeout(Duration::from_secs(1), session.sleep())
                .await
                .unwrap()
                .is_some()
        );
        session.reconcile(None).unwrap();
        assert_eq!(
            playback.lock().unwrap().events,
            [AudioPlayerEvent::Anchor, AudioPlayerEvent::AddedDataToRing, AudioPlayerEvent::Start]
        );
        assert!(matches!(session.start_deadline, Deadline::Never));
        session.reconcile(None).unwrap();
        session.on_eof(None);
        drop(session);
        let mut playback = playback.lock().unwrap();
        assert_eq!(
            playback.events,
            [
                AudioPlayerEvent::Anchor,
                AudioPlayerEvent::AddedDataToRing,
                AudioPlayerEvent::Start,
                AudioPlayerEvent::Stop
            ]
        );
        assert_eq!(
            playback
                .ring
                .as_mut()
                .unwrap()
                .iter_segments(4, false)
                .collect::<Vec<_>>(),
            [crate::audio::RingSegment::Data(&[1, 2, 3, 4])]
        );
    }

    /// Offline fixture (issue #641): synthetic RTP audio + RTCP time-sync
    /// response + POST /feedback request against the receiver route. Asserts
    /// the normal-audio timebase policy: arrival-time latency-buffer pacing
    /// for audio, media clock usable where negotiated, unsynchronized remote
    /// clock input fails closed, and feedback is accepted on the route as
    /// diagnostics (not audio PTS), with or without a parseable payload.
    #[tokio::test]
    async fn normal_audio_timebase_policy_fixture() {
        use crate::{
            carplay_rx::{
                AirPlayReceiverProfile, AirPlayReceiverSink,
                sink::{AirPlayReceiver, AirPlayServerShared},
            },
            clock::{MediaClock, MediaClockProxy, MediaClockSession, NtpU64, RtcpTimeSyncPacket},
            msg::{StreamFeedback, StreamType},
            rtsp_frame::{HttpStatus, RtspMethod, RtspRequest, RtspResponse},
        };
        use catplay_hap::HomekitStorageFile;
        use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
        use macaddr::MacAddr6;
        use std::sync::{Arc, Mutex};

        struct RouteSink;
        impl AsyncShutdown for RouteSink {}
        impl EventSleeper for RouteSink {}
        impl EventReconciler for RouteSink {
            type Error = RtspError;
        }
        impl AirPlayReceiverSink for RouteSink {}

        // --- synthetic RTP audio (arrival-time pacing, no media-clock PTS) ---
        let playback = Arc::new(Mutex::new(Playback::default()));
        let mut session = RtpSession::new_with_cipher(
            RtpCipher::None,
            Duration::from_millis(20),
            Decoder,
            Box::new(Player(playback.clone())),
        )
        .unwrap();
        // no timestamp negotiation / no media clock: start is driven by latency buffer only
        assert!(matches!(session.start_deadline, Deadline::Never));
        let header = RtpHeader::from_buf(&[0x80, 0x60, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]).unwrap();
        let mut packet = header.to_buf().to_vec();
        packet.extend_from_slice(&[10, 20, 30, 40]);
        session.on_recv(&mut packet).unwrap();
        let events = playback.lock().unwrap().events.clone();
        assert_eq!(events, [AudioPlayerEvent::Anchor, AudioPlayerEvent::AddedDataToRing]);
        // start deadline is set from arrival-time buffer (latency), not a media-clock PTS
        assert!(session.player.as_ref().unwrap().start_deadline().is_some());

        // --- RTCP time-sync response + media clock (used where negotiated) ---
        let clock_session = Arc::new(Mutex::new(MediaClockSession::new()));
        let clock = MediaClockProxy::new(clock_session.clone());
        assert!(!clock.is_synchronized());
        // unsynchronized input fails closed
        assert!(clock.decode_remote(NtpU64(0x0000_0001_0000_0000)).is_none());
        assert!(clock.encode_remote(std::time::Instant::now()).is_none());

        // Feed synthetic RTCP time-sync responses until synchronized.
        for i in 0..8u64 {
            let base = 1_000_000_000u64 + i * 10_000_000;
            let t1 = NtpU64(base);
            let t2 = NtpU64(base + 5_000_000);
            let t3 = NtpU64(base + 5_100_000);
            let resp = RtcpTimeSyncPacket::build_response(t1, t2, t3);
            let wire = resp.serialize();
            let parsed = RtcpTimeSyncPacket::parse(&wire).expect("synthetic RTCP time-sync parses");
            clock_session.lock().unwrap().feed(parsed);
        }
        assert!(clock.is_synchronized(), "media clock synchronizes after RTCP time-sync responses");
        assert!(clock.decode_remote(NtpU64(1_005_000_000)).is_some(), "synchronized clock decodes remote timestamps");

        // --- POST /feedback route (diagnostics-only; not used for audio PTS mapping) ---
        let feedback = StreamFeedback {
            sr: Some(44100.0),
            stream_type: StreamType::MainAudio,
            stream_connection_id: 42,
            sample_time: Some(48_000),
            timestamp: Some(1_234_567),
            timestamp_raw_ns: Some(9_000_000_000),
        };
        assert_eq!(feedback.stream_connection_id, 42);
        assert_eq!(feedback.sample_time, Some(48_000));
        assert_eq!(feedback.timestamp_raw_ns, Some(9_000_000_000));

        // The normal audio path accepts feedback as diagnostics via the
        // POST /feedback route; it does not map these timestamps into audio
        // PTS scheduling.
        let mut receiver = AirPlayReceiver::new(
            "lo",
            MacAddr6::from([0; 6]),
            HomekitStorageFile::memory(),
            None,
            AirPlayServerShared::new(),
            Box::new(RouteSink),
            AirPlayReceiverProfile::CarPlay,
        );

        // Parseable StreamFeedback plist payload is accepted with 200.
        let mut req = RtspRequest::new(RtspMethod::Post, "/feedback");
        req.set_plist(feedback).unwrap();
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        receiver.process_request(&req, &mut resp).await.unwrap();
        assert_eq!(resp.status, HttpStatus::Ok);

        // Unparseable payload is still accepted with 200.
        let mut req = RtspRequest::new(RtspMethod::Post, "/feedback");
        req.payload.extend_from_slice(b"not-a-binary-plist");
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        receiver.process_request(&req, &mut resp).await.unwrap();
        assert_eq!(resp.status, HttpStatus::Ok);

        assert!(session.player.as_ref().unwrap().start_deadline().is_some());
    }
}
