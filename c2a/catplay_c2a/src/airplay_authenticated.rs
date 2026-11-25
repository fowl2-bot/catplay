//! Authenticated ChaCha media admission. No runtime listener is enabled.
use crate::airplay::{Authority, Error, Invalidation, SessionConfig, TimedFrame, VideoSession};
use crate::airplay_adapter::checked_remote_pts;
use bytes::BytesMut;
use catplay_carplay::clock::MediaClockBox;
use catplay_carplay::screen::{AuthenticatedScreenDecoder, RestrictedScreenEvent};
use std::time::{Duration, Instant};

/// Exactly one consumed record, or a partial record awaiting more bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticatedMirrorEvent {
    Pending,
    Configured,
    ConfigurationPending,
    PictureQueued,
    PictureDropped,
    Ignored,
}

/// Separate AEAD receive path: do not feed ChaCha records into the
/// legacy AES-shaped MirrorMedia callback. A trusted owner must bind
/// the authenticated control/socket pair, drive timers, and close/reset
/// the transport on terminal state. No runtime call site is enabled.
pub struct AuthenticatedMirrorIngress {
    decoder: AuthenticatedScreenDecoder,
    clock: MediaClockBox,
    video: VideoSession,
    epoch: u64,
    max_skew: Duration,
    configured: bool,
    require_config_proof: bool,
    pending_config: Option<Vec<u8>>,
    limits: crate::airplay::Limits,
    clock_used: bool,
    partial_since: Option<Instant>,
    max_read_bytes: usize,
}

impl AuthenticatedMirrorIngress {
    pub fn new(
        config: SessionConfig,
        authority: Authority,
        now: Instant,
        shared_secret: [u8; 32],
        stream_id: u64,
        clock: MediaClockBox,
    ) -> Result<Self, Error> {
        // Fixed conservative wire budget; the native gate independently
        // enforces the caller's configured allocation/NAL limits.
        const MAX_PICTURE: usize = 512 * 1024;
        Ok(Self {
            decoder: AuthenticatedScreenDecoder::new(shared_secret, stream_id, MAX_PICTURE).map_err(|_| Error::Configuration)?,
            clock,
            video: VideoSession::new_native(config, authority, now)?,
            epoch: authority.epoch,
            max_skew: config.max_skew,
            configured: false,
            require_config_proof: false,
            pending_config: None,
            limits: config.ingress,
            clock_used: false,
            partial_since: None,
            max_read_bytes: MAX_PICTURE + 128 + 16 + 16384,
        })
    }

    pub fn terminal(&self) -> Option<Invalidation> {
        self.video.terminal()
    }
    pub fn revoke(&mut self) -> Invalidation {
        self.pending_config.take();
        self.decoder.invalidate();
        self.video.revoke()
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        let result = self.video.tick(now).and_then(|()| {
            if (self.clock_used && !self.clock.is_synchronized())
                || self
                    .partial_since
                    .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(500))
            {
                Err(Error::Clock)
            } else {
                Ok(())
            }
        });
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn update_authority(&mut self, a: Authority, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        if a.epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = self.video.update_authority(a, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    /// Process at most one complete record. Caller must cap socket reads
    /// before appending, immediately drain complete records, and never
    /// continue using the buffer after an error or suspension.
    pub fn decode(&mut self, input: &mut BytesMut, now: Instant) -> Result<AuthenticatedMirrorEvent, Error> {
        self.tick(now)?;
        let result = self.decode_inner(input, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    fn decode_inner(&mut self, input: &mut BytesMut, now: Instant) -> Result<AuthenticatedMirrorEvent, Error> {
        if input.len() > self.max_read_bytes {
            return Err(Error::Budget);
        }
        if !input.is_empty() {
            self.partial_since.get_or_insert(now);
        }
        let Some(event) = self.decoder.decode(input).map_err(|_| Error::Header)? else {
            return Ok(AuthenticatedMirrorEvent::Pending);
        };
        self.partial_since = if input.is_empty() { None } else { Some(now) };
        match event {
            RestrictedScreenEvent::Configuration(avcc) => {
                // Clear configuration is never evidence of authorization.
                // Require a fresh connection for any subsequent config.
                if self.configured || self.pending_config.is_some() {
                    return Err(Error::Configuration);
                }
                if self.require_config_proof {
                    self.pending_config = Some(avcc.to_vec());
                    return Ok(AuthenticatedMirrorEvent::ConfigurationPending);
                } else {
                    self.video.configure_native(self.epoch, &avcc, now)?;
                    self.configured = true;
                }
                Ok(AuthenticatedMirrorEvent::Configured)
            }
            RestrictedScreenEvent::Picture(picture) => {
                if !self.configured && self.pending_config.is_none() {
                    return Err(Error::Configuration);
                }
                let pts = checked_remote_pts(self.clock.as_ref(), picture.timestamp(), now, self.max_skew)?;
                let data = picture.into_payload();
                // Explicit bounded copy: split BytesMut can share the
                // underlying socket read allocation. Avoid retaining it.
                let mut owned = Vec::new();
                owned
                    .try_reserve_exact(data.len())
                    .map_err(|_| Error::Budget)?;
                owned.extend_from_slice(&data);
                let proving = self.pending_config.is_some();
                if let Some(config) = self.pending_config.take() {
                    crate::airplay::verify_initial_avcc(&config, &mut owned, self.limits)?;
                    self.video.configure_native(self.epoch, &config, now)?;
                    self.configured = true;
                }
                self.clock_used = true;
                let queued = self.video.push_native(self.epoch, owned, pts, now)?;
                if proving && !queued {
                    return Err(Error::KeyframeRequired);
                }
                Ok(if queued {
                    AuthenticatedMirrorEvent::PictureQueued
                } else {
                    AuthenticatedMirrorEvent::PictureDropped
                })
            }
            RestrictedScreenEvent::Ignored => Ok(AuthenticatedMirrorEvent::Ignored),
            RestrictedScreenEvent::Suspended => {
                self.revoke();
                Err(Error::Permission)
            }
        }
    }
    /// EOF is terminal; a partial record is an additional framing error.
    pub fn finish(&mut self, input: &mut BytesMut) -> Result<(), Error> {
        let truncated = !input.is_empty() || self.partial_since.is_some();
        input.clear();
        self.revoke();
        if truncated { Err(Error::Header) } else { Ok(()) }
    }

    /// Maximum bytes that may be buffered by the socket owner.
    pub fn read_budget(&self) -> usize {
        self.max_read_bytes
    }

    pub fn take(&mut self, now: Instant) -> Result<Option<TimedFrame>, Error> {
        self.tick(now)?;
        let result = self.video.take(now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn check_write(&mut self, epoch: u64, pts: Instant, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        let result = self.video.check_write(epoch, pts, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn acknowledge_release(&mut self, epoch: u64, pts: Instant) -> Result<(), Error> {
        self.video.acknowledge_release(epoch, pts)
    }
}

use crate::airplay::{MediaSocket, SocketRead};
use catplay_carplay::screen::rx::MediaPeerBinding;
use std::net::{Shutdown, TcpStream};

/// Outcome of one bounded, nonblocking owner poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketPoll {
    Idle,
    Progress(AuthenticatedMirrorEvent),
    Eof,
}

/// One accepted reverse socket and its unique media generation. All
/// operations must run on the serialized screen owner. Drive poll even
/// when the socket is idle (proposed 10 ms interval); do not wait solely
/// on readability. This type does not start a listener or a task.
/// TransportResetRequired must be acted on by the output owner.
pub struct AuthenticatedMirrorSocket {
    socket: MediaSocket,
    ingress: AuthenticatedMirrorIngress,
    input: BytesMut,
    control: Option<catplay_carplay::carplay_rx::sink::MirrorControlTrust>,
    authority_feed: Option<crate::airplay::AuthorityReader>,
}

impl AuthenticatedMirrorSocket {
    /// The caller must derive the binding from verified RTSP control,
    /// not from the accepted media socket itself. Address binding is
    /// only supplemental to the authenticated cipher.
    pub fn adopt(
        stream: TcpStream,
        binding: MediaPeerBinding,
        mut ingress: AuthenticatedMirrorIngress,
        now: Instant,
    ) -> Result<Self, Error> {
        let endpoints = stream.local_addr().ok().zip(stream.peer_addr().ok());
        if !endpoints.is_some_and(|(local, peer)| binding.matches(local, peer)) {
            let _ = stream.shutdown(Shutdown::Both);
            ingress.revoke();
            return Err(Error::Permission);
        }
        ingress.tick(now)?;
        let socket = MediaSocket::adopt(stream).map_err(|_| Error::Header)?;
        Ok(Self {
            socket,
            ingress,
            input: BytesMut::new(),
            control: None,
            authority_feed: None,
        })
    }
    /// Production admission uses the verified, one-shot receiver offer.
    pub fn from_verified_transport(
        transport: catplay_carplay::carplay_rx::sink::VerifiedMirrorTransport,
        config: SessionConfig,
        authority: Authority,
        now: Instant,
    ) -> Result<Self, Error> {
        let (socket, binding, trust, secret, stream_id, clock) = transport.into_parts();
        if !trust.valid() {
            return Err(Error::Permission);
        }
        let mut ingress = AuthenticatedMirrorIngress::new(config, authority, now, secret, stream_id, clock)?;
        ingress.require_config_proof = true;
        let mut owner = Self::adopt(socket, binding, ingress, now)?;
        owner.control = Some(trust);
        Ok(owner)
    }
    pub(crate) fn control_trust(&self) -> Option<&catplay_carplay::carplay_rx::sink::MirrorControlTrust> {
        self.control.as_ref()
    }
    pub(crate) fn authority_feed(&self) -> Option<&crate::airplay::AuthorityReader> {
        self.authority_feed.as_ref()
    }
    pub fn has_verified_control(&self) -> bool {
        self.control.as_ref().is_some_and(|t| t.valid())
    }
    pub fn bind_authority_feed(&mut self, feed: crate::airplay::AuthorityReader) -> Result<(), Error> {
        if self.authority_feed.is_some() || feed.current(Instant::now())?.epoch != self.epoch() {
            return Err(Error::Permission);
        }
        self.authority_feed = Some(feed);
        Ok(())
    }
    fn check_control(&mut self) -> Result<(), Error> {
        if self
            .authority_feed
            .as_ref()
            .is_some_and(|feed| feed.current(Instant::now()).is_err())
        {
            self.revoke();
            return Err(Error::Permission);
        }

        if self.control.as_ref().is_some_and(|t| !t.valid()) {
            self.revoke();
            return Err(Error::Permission);
        }
        Ok(())
    }
    pub fn epoch(&self) -> u64 {
        self.ingress.epoch
    }
    pub fn terminal(&self) -> Option<Invalidation> {
        self.ingress.terminal()
    }
    pub fn revoke(&mut self) -> Invalidation {
        self.socket.close();
        self.input = BytesMut::new();
        self.ingress.revoke()
    }
    fn checked<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if result.is_err() {
            self.revoke();
        }
        result
    }
    /// At most one record and one bounded read per invocation. The
    /// caller may immediately poll again after Progress, but should
    /// cap its scheduling burst. No read is performed before expiry
    /// and existing buffered data are checked.
    /// Expiry-only check while exclusive output SETUP is pending.
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        self.check_control()?;
        let result = self.ingress.tick(now);
        self.checked(result)
    }

    pub fn poll(&mut self, now: Instant) -> Result<SocketPoll, Error> {
        let result = self.poll_inner(now);
        self.checked(result)
    }
    fn poll_inner(&mut self, now: Instant) -> Result<SocketPoll, Error> {
        self.check_control()?;
        self.ingress.tick(now)?;
        if !self.input.is_empty() {
            let event = self.ingress.decode(&mut self.input, now)?;
            if event != AuthenticatedMirrorEvent::Pending {
                return Ok(SocketPoll::Progress(event));
            }
        }
        let remaining = self
            .ingress
            .read_budget()
            .checked_sub(self.input.len())
            .ok_or(Error::Budget)?;
        match self.socket.read(remaining).map_err(|_| Error::Header)? {
            SocketRead::Pending => Ok(SocketPoll::Idle),
            SocketRead::Eof => {
                self.ingress.finish(&mut self.input)?;
                self.input = BytesMut::new();
                Ok(SocketPoll::Eof)
            }
            SocketRead::Data(bytes) => {
                // No reserve based on a peer-provided header. Read only
                // bounded bytes; the input allocation may grow
                // geometrically (logical length bound is exact).
                self.input.extend_from_slice(bytes);
                let event = self.ingress.decode(&mut self.input, now)?;
                Ok(SocketPoll::Progress(event))
            }
        }
    }
    pub fn update_authority(&mut self, a: Authority, now: Instant) -> Result<(), Error> {
        self.check_control()?;
        let result = self.ingress.update_authority(a, now);
        if self.ingress.terminal().is_some() {
            self.revoke();
        }
        result
    }
    pub fn take(&mut self, now: Instant) -> Result<Option<TimedFrame>, Error> {
        self.check_control()?;
        let result = self.ingress.take(now);
        self.checked(result)
    }
    pub fn check_write(&mut self, epoch: u64, pts: Instant, now: Instant) -> Result<(), Error> {
        self.check_control()?;
        let result = self.ingress.check_write(epoch, pts, now);
        self.checked(result)
    }
    pub fn acknowledge_release(&mut self, epoch: u64, pts: Instant) -> Result<(), Error> {
        self.ingress.acknowledge_release(epoch, pts)
    }
}
impl Drop for AuthenticatedMirrorSocket {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;
    use crate::airplay::Eligibility;
    use catplay_carplay::clock::{MediaClock, NtpU64};
    use catplay_carplay::screen::{ScreenFrame, ScreenFrameCodec, ScreenFrameHeader, ScreenOpCode, Value64};
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};

    const SECRET: [u8; 32] = [7; 32];
    const STREAM: u64 = 42;
    struct FixtureClock(Instant);
    impl MediaClock for FixtureClock {
        fn is_synchronized(&self) -> bool {
            true
        }
        fn decode_remote(&self, pts: NtpU64) -> Option<Instant> {
            self.0
                .checked_add(Duration::from_nanos(u64::try_from(pts.as_nanos()).ok()?))
        }
        fn decode_local(&self, pts: NtpU64) -> Instant {
            self.decode_remote(pts).unwrap()
        }
        fn encode_local(&self, pts: Instant) -> NtpU64 {
            NtpU64::from_monotonic_nanos(pts.saturating_duration_since(self.0).as_nanos() as i128)
        }
        fn encode_remote(&self, pts: Instant) -> Option<NtpU64> {
            Some(self.encode_local(pts))
        }
    }
    fn authority(now: Instant) -> Authority {
        Authority {
            epoch: 9,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        }
    }
    fn ingress(now: Instant) -> AuthenticatedMirrorIngress {
        AuthenticatedMirrorIngress::new(
            SessionConfig::default(),
            authority(now),
            now,
            SECRET,
            STREAM,
            Box::new(FixtureClock(now)),
        )
        .unwrap()
    }
    fn pair() -> (TcpStream, TcpStream, MediaPeerBinding) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tx = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (rx, _) = l.accept().unwrap();
        // Fixture emulates control endpoints on the same hosts, with
        // arbitrary, different ports. Production derives them from RTSP.
        let mut local = rx.local_addr().unwrap();
        local.set_port(7000);
        let mut peer = rx.peer_addr().unwrap();
        peer.set_port(7001);
        let b = MediaPeerBinding::new(local, peer).unwrap();
        (rx, tx, b)
    }
    fn closed(tx: &mut TcpStream) {
        tx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!(tx.read(&mut [0; 1]).unwrap(), 0);
    }
    #[test]
    fn negotiation_tick_does_not_consume_media_and_expiry_closes_source() {
        let now = Instant::now();
        let (rx, mut tx, binding) = pair();
        let mut source = AuthenticatedMirrorSocket::adopt(rx, binding, ingress(now), now).unwrap();
        // A complete malformed header would fail actual media polling.
        tx.write_all(&[255; 128]).unwrap();
        source.tick(now).unwrap();
        assert!(source.terminal().is_none());
        assert_eq!(source.tick(now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(source.terminal(), Some(Invalidation::Discarded));
    }

    #[test]
    fn owner_idle_expiry_closes_socket_without_media() {
        let now = Instant::now();
        let (rx, mut tx, b) = pair();
        let mut s = AuthenticatedMirrorSocket::adopt(rx, b, ingress(now), now).unwrap();
        assert_eq!(s.poll(now), Ok(SocketPoll::Idle));
        assert_eq!(s.poll(now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(s.terminal(), Some(Invalidation::Discarded));
        closed(&mut tx);
    }
    #[test]
    fn owner_rejects_wrong_endpoint_and_clean_eof() {
        let now = Instant::now();
        let (rx, mut tx, _) = pair();
        let b = MediaPeerBinding::new("127.0.0.1:7000".parse().unwrap(), "127.0.0.2:7001".parse().unwrap()).unwrap();
        assert!(matches!(
            AuthenticatedMirrorSocket::adopt(rx, b, ingress(now), now),
            Err(Error::Permission)
        ));
        closed(&mut tx);
        let (rx, tx, b) = pair();
        let mut s = AuthenticatedMirrorSocket::adopt(rx, b, ingress(now), now).unwrap();
        tx.shutdown(Shutdown::Write).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match s.poll(now).unwrap() {
                SocketPoll::Eof => break,
                SocketPoll::Idle if Instant::now() < deadline => std::thread::yield_now(),
                _ => panic!("expected EOF"),
            }
        }
        assert_eq!(s.terminal(), Some(Invalidation::Discarded));
    }
    fn fixture() -> (Vec<u8>, Vec<u8>) {
        let bytes = include_bytes!("../../../experiments/airplay/sample.h264");
        let mut offsets: Vec<_> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == [0, 0, 0, 1]).then_some(i))
            .collect();
        offsets.push(bytes.len());
        let nals: Vec<_> = offsets.windows(2).map(|w| &bytes[w[0] + 4..w[1]]).collect();
        let sps = nals.iter().find(|n| n[0] & 31 == 7).unwrap();
        let pps = nals.iter().find(|n| n[0] & 31 == 8).unwrap();
        let mut cfg = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
        cfg.extend((sps.len() as u16).to_be_bytes());
        cfg.extend_from_slice(sps);
        cfg.push(1);
        cfg.extend((pps.len() as u16).to_be_bytes());
        cfg.extend_from_slice(pps);
        let mut pic = Vec::new();
        for n in nals.into_iter().filter(|n| n[0] & 31 == 5) {
            pic.extend((n.len() as u32).to_be_bytes());
            pic.extend_from_slice(n);
        }
        (cfg, pic)
    }
    #[test]
    fn owner_authenticated_picture_and_expiry_requires_output_reset() {
        let now = Instant::now();
        let (rx, mut tx, b) = pair();
        let mut s = AuthenticatedMirrorSocket::adopt(rx, b, ingress(now), now).unwrap();
        let (config, picture) = fixture();
        let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
        let mut bytes = BytesMut::new();
        let cfg = ScreenFrame::new(
            ScreenFrameHeader {
                opcode: ScreenOpCode::VideoConfig,
                ..Default::default()
            },
            BytesMut::from(config.as_slice()),
        );
        sender.encode(cfg, &mut bytes).unwrap();
        let mut h = ScreenFrameHeader {
            opcode: ScreenOpCode::VideoFrame,
            ..Default::default()
        };
        h.params[0] = Value64::from_u64(0);
        sender
            .encode(ScreenFrame::new(h, BytesMut::from(picture.as_slice())), &mut bytes)
            .unwrap();
        tx.write_all(&bytes).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut configured = false;
        loop {
            match s.poll(now).unwrap() {
                SocketPoll::Progress(AuthenticatedMirrorEvent::Configured) => configured = true,
                SocketPoll::Progress(AuthenticatedMirrorEvent::PictureQueued) => break,
                SocketPoll::Progress(AuthenticatedMirrorEvent::Pending) | SocketPoll::Idle if Instant::now() < deadline => {
                    std::thread::yield_now()
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert!(configured);
        let f = s.take(now).unwrap().unwrap();
        assert!(f.frame.is_keyframe());
        s.check_write(f.epoch, f.pts, now).unwrap();
        assert_eq!(s.poll(now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(s.terminal(), Some(Invalidation::TransportResetRequired));
        closed(&mut tx);
    }

    #[test]
    fn strict_config_requires_matching_authenticated_parameter_sets() {
        for (include_sets, corrupt) in [(true, false), (false, false), (true, true)] {
            let now = Instant::now();
            let mut i = ingress(now);
            i.require_config_proof = true;
            let (config, picture) = fixture();
            let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
            let mut wire = BytesMut::new();
            sender
                .encode(
                    ScreenFrame::new(
                        ScreenFrameHeader {
                            opcode: ScreenOpCode::VideoConfig,
                            ..Default::default()
                        },
                        BytesMut::from(config.as_slice()),
                    ),
                    &mut wire,
                )
                .unwrap();
            assert_eq!(i.decode(&mut wire, now), Ok(AuthenticatedMirrorEvent::ConfigurationPending));
            assert!(!i.configured);
            assert!(i.take(now).unwrap().is_none());
            let mut payload = Vec::new();
            if include_sets {
                let mut pos = 6usize;
                for n in 0..2 {
                    let size = u16::from_be_bytes(config[pos..pos + 2].try_into().unwrap()) as usize;
                    pos += 2;
                    payload.extend_from_slice(&(size as u32).to_be_bytes());
                    payload.extend_from_slice(&config[pos..pos + size]);
                    pos += size;
                    if n == 0 {
                        pos += 1;
                    }
                }
                if corrupt {
                    payload[5] ^= 1;
                }
            }
            payload.extend_from_slice(&picture);
            sender
                .encode(
                    ScreenFrame::new(
                        ScreenFrameHeader {
                            opcode: ScreenOpCode::VideoFrame,
                            ..Default::default()
                        },
                        BytesMut::from(payload.as_slice()),
                    ),
                    &mut wire,
                )
                .unwrap();
            let r = i.decode(&mut wire, now);
            if include_sets && !corrupt {
                assert_eq!(r, Ok(AuthenticatedMirrorEvent::PictureQueued));
                assert!(i.take(now).unwrap().unwrap().frame.is_keyframe());
            } else {
                assert_eq!(r, Err(Error::Configuration));
                assert!(i.terminal().is_some());
            }
        }
    }

    #[test]
    fn av_owner_rejects_unverified_audio_even_with_matching_epoch_and_closes_video() {
        use crate::airplay::{AuthorityPublisher, PcmFormat};
        use crate::airplay_adapter::H264Capabilities;
        use crate::airplay_audio::{AudioAnchor, NativeAudioIngress, PcmByteOrder};
        use crate::airplay_audio_bridge::NativeAudioBridge;
        use crate::airplay_audio_output::{CarAudioAnchor, NativeAudioOutput};
        use crate::airplay_bridge::AuthenticatedMirrorBridge;
        use std::net::UdpSocket;
        let now = Instant::now();
        let (_publisher, reader) = AuthorityPublisher::new(authority(now), now).unwrap();
        let (rx, mut phone, binding) = pair();
        let mut source = AuthenticatedMirrorSocket::adopt(rx, binding, ingress(now), now).unwrap();
        source.bind_authority_feed(reader.clone()).unwrap();
        let (tx, mut car, _) = pair();
        let (_, clock) = catplay_carplay::clock::TimingServer::new();
        let mut video = AuthenticatedMirrorBridge::new(
            source,
            tx,
            ScreenFrameCodec::chacha([17; 32], 11, false),
            clock.boxed(),
            H264Capabilities {
                max_width: 1920,
                max_height: 1080,
                max_level: 42,
                baseline: true,
                main: true,
                high: true,
            },
            Duration::from_millis(75),
        )
        .unwrap();
        let format = PcmFormat { rate: 48000, channels: 2 };
        let input = NativeAudioIngress::new(
            [13; 32],
            4,
            1,
            96,
            format,
            format,
            PcmByteOrder::BigEndian,
            AudioAnchor {
                rtp_timestamp: 1,
                source_timestamp: NtpU64::ZERO,
            },
            Box::new(FixtureClock(now)),
            reader.clone(),
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        let car_audio = UdpSocket::bind("127.0.0.1:0").unwrap();
        let out = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = car_audio.local_addr().unwrap();
        out.connect(peer).unwrap();
        let output = NativeAudioOutput::adopt(
            out,
            MediaPeerBinding::new("127.0.0.1:0".parse().unwrap(), peer).unwrap(),
            peer,
            [14; 32],
            5,
            format,
            CarAudioAnchor { pts: now, sample_time: 1 },
            0,
            96,
            reader,
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        let phone_audio = UdpSocket::bind("127.0.0.1:0").unwrap();
        let inp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = phone_audio.local_addr().unwrap();
        inp.connect(peer).unwrap();
        let audio = NativeAudioBridge::adopt(
            inp,
            MediaPeerBinding::new("127.0.0.1:0".parse().unwrap(), peer).unwrap(),
            peer,
            input,
            output,
        )
        .unwrap();
        assert_eq!(video.attach_audio(audio), Err(Error::Permission));
        assert!(video.terminal().is_some());
        closed(&mut phone);
        closed(&mut car);
    }

    #[test]
    fn bridge_emits_real_ciphertext_and_closes_both_sockets_on_revocation() {
        use crate::airplay::WriteProgress;
        use crate::airplay_adapter::H264Capabilities;
        use crate::airplay_bridge::AuthenticatedMirrorBridge;
        use catplay_carplay::screen::{AuthenticatedScreenDecoder, RestrictedScreenEvent};

        let (_, car_clock) = catplay_carplay::clock::TimingServer::new();
        assert!(!car_clock.is_synchronized());
        let now = Instant::now();
        let (rx, mut sender_socket, binding) = pair();
        let source = AuthenticatedMirrorSocket::adopt(rx, binding, ingress(now), now).unwrap();
        let (car_tx, mut car_rx, _) = pair();
        let car_secret = [19; 32];
        let car_stream = 43;
        let mut bridge = AuthenticatedMirrorBridge::new(
            source,
            car_tx,
            ScreenFrameCodec::chacha(car_secret, car_stream, false),
            car_clock.boxed(),
            H264Capabilities {
                max_width: 1920,
                max_height: 1080,
                max_level: 42,
                baseline: true,
                main: true,
                high: true,
            },
            Duration::from_millis(75),
        )
        .unwrap();
        let (config, picture) = fixture();
        let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
        let mut bytes = BytesMut::new();
        sender
            .encode(
                ScreenFrame::new(
                    ScreenFrameHeader {
                        opcode: ScreenOpCode::VideoConfig,
                        ..Default::default()
                    },
                    BytesMut::from(config.as_slice()),
                ),
                &mut bytes,
            )
            .unwrap();
        let mut h = ScreenFrameHeader {
            opcode: ScreenOpCode::VideoFrame,
            ..Default::default()
        };
        h.params[0] = Value64::from_u64(0);
        sender
            .encode(ScreenFrame::new(h, BytesMut::from(picture.as_slice())), &mut bytes)
            .unwrap();
        sender_socket.write_all(&bytes).unwrap();
        let deadline = now + Duration::from_millis(200);
        loop {
            match bridge.poll().unwrap().output {
                WriteProgress::Complete(_) => break,
                _ if Instant::now() < deadline => std::thread::yield_now(),
                _ => panic!("no bridge output"),
            }
        }
        // Explicit revoke closes both endpoints. Any already accepted
        // kernel bytes remain observable, not retractable.
        assert_eq!(bridge.revoke(), Invalidation::TransportResetRequired);
        closed(&mut sender_socket);
        car_rx
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut received = Vec::new();
        car_rx.read_to_end(&mut received).unwrap();
        let mut wire = BytesMut::from(received.as_slice());
        let mut decoder = AuthenticatedScreenDecoder::new(car_secret, car_stream, 512 * 1024).unwrap();
        assert!(matches!(
            decoder.decode(&mut wire).unwrap(),
            Some(RestrictedScreenEvent::Configuration(_))
        ));
        match decoder.decode(&mut wire).unwrap() {
            Some(RestrictedScreenEvent::Picture(p)) => assert_eq!(&p.into_payload()[..], picture.as_slice()),
            _ => panic!("missing authenticated picture"),
        }
        assert!(wire.is_empty());
    }

    #[test]
    fn actual_cipher_rejects_header_body_and_tag_tampering_and_replay() {
        use catplay_carplay::screen::{AuthenticatedScreenDecoder, RestrictedScreenEvent};
        let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
        let mut h = ScreenFrameHeader {
            opcode: ScreenOpCode::VideoFrame,
            ..Default::default()
        };
        h.params[0] = Value64::from_u64(42);
        let mut wire = BytesMut::new();
        sender
            .encode(ScreenFrame::new(h, BytesMut::from(&b"cipher fixture"[..])), &mut wire)
            .unwrap();
        for index in [8, 128, wire.len() - 1] {
            let mut decoder = AuthenticatedScreenDecoder::new(SECRET, STREAM, 512 * 1024).unwrap();
            let mut bad = wire.clone();
            bad[index] ^= 1;
            assert!(decoder.decode(&mut bad).is_err());
            assert!(decoder.is_terminal());
            assert!(decoder.decode(&mut wire.clone()).is_err());
        }
        let mut decoder = AuthenticatedScreenDecoder::new(SECRET, STREAM, 512 * 1024).unwrap();
        assert!(matches!(
            decoder.decode(&mut wire.clone()).unwrap(),
            Some(RestrictedScreenEvent::Picture(_))
        ));
        assert!(decoder.decode(&mut wire.clone()).is_err());
        assert!(decoder.is_terminal());
    }
}
