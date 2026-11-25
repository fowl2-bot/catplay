//! Restricted native PCM RTP adapter. The control owner must establish
//! distinct negotiated audio stream keys, bind endpoints and supply a
//! trusted RTP-to-source-clock anchor. No production receiver calls this.
use crate::{
    airplay::{AudioHandoff, AudioTimeline, AuthorityReader, Error, PcmFormat, TimedPcm},
    airplay_adapter::checked_remote_pts,
};
use catplay_carplay::{
    clock::{MediaClockBox, NtpU64},
    rtp::{AsRtpPacket, RTP_PACKET_MAX, RTP_PACKET_OVERHEAD_CHACHA, RtpChaChaDecoder},
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum PcmByteOrder {
    BigEndian,
    LittleEndian,
}
/// Anchor provenance belongs to the verified control/timing owner.
/// Raw RTCP sync or arrival time alone is not trusted evidence.
pub struct AudioAnchor {
    pub rtp_timestamp: u32,
    pub source_timestamp: NtpU64,
}
pub struct NativeAudioIngress {
    cipher: Option<RtpChaChaDecoder>,
    clock: MediaClockBox,
    handoff: AudioHandoff,
    timeline: AudioTimeline,
    anchor_pts: Instant,
    anchor: AudioAnchor,
    frames: u64,
    format: PcmFormat,
    order: PcmByteOrder,
    ssrc: u32,
    payload_type: u8,
    next_seq: Option<u16>,
    last_nonce: Option<u64>,
    max_age: Duration,
}
impl NativeAudioIngress {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        secret: [u8; 32],
        stream_id: u64,
        ssrc: u32,
        payload_type: u8,
        source: PcmFormat,
        car: PcmFormat,
        order: PcmByteOrder,
        anchor: AudioAnchor,
        clock: MediaClockBox,
        authority: AuthorityReader,
        now: Instant,
        max_age: Duration,
    ) -> Result<Self, Error> {
        let format = PcmFormat::matched(source, car)?;
        if stream_id == 0 || ssrc == 0 || payload_type > 127 {
            return Err(Error::Configuration);
        }
        let handoff = AudioHandoff::new(format, authority, now, max_age)?;
        let pts = checked_remote_pts(clock.as_ref(), anchor.source_timestamp.0, now, max_age)?;
        let timeline = AudioTimeline::new(format, anchor.rtp_timestamp, pts)?;
        Ok(Self {
            cipher: Some(RtpChaChaDecoder::new(secret, stream_id, true)),
            clock,
            handoff,
            timeline,
            anchor_pts: pts,
            anchor,
            frames: 0,
            format,
            order,
            ssrc,
            payload_type,
            next_seq: None,
            last_nonce: None,
            max_age,
        })
    }
    pub(crate) fn anchor_pts(&self) -> Instant {
        self.anchor_pts
    }
    pub(crate) fn authority(&self) -> &AuthorityReader {
        self.handoff.authority()
    }
    pub fn epoch(&self) -> u64 {
        self.handoff.epoch()
    }
    pub fn format(&self) -> PcmFormat {
        self.format
    }
    pub fn terminal(&self) -> bool {
        self.cipher.is_none()
    }
    pub fn revoke(&mut self) {
        self.cipher.take();
        self.handoff.revoke();
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        let result = if self.cipher.is_none() {
            Err(Error::Epoch)
        } else if !self.clock.is_synchronized() {
            Err(Error::Clock)
        } else {
            self.handoff.tick(now)
        };
        if result.is_err() {
            self.revoke();
        }
        result
    }
    /// Mutates only the supplied bounded datagram; the AEAD decoder
    /// authenticates timestamp/SSRC and payload. Sequence and payload
    /// type are clear header fields, checked for consistency only.
    pub fn ingest(&mut self, packet: &mut [u8], now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        let result = self.ingest_inner(packet, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    fn ingest_inner(&mut self, packet: &mut [u8], now: Instant) -> Result<(), Error> {
        if !(RTP_PACKET_OVERHEAD_CHACHA + 4..=RTP_PACKET_MAX).contains(&packet.len()) || packet[0] != 0x80 {
            return Err(Error::Header);
        }
        let nonce = u64::from_le_bytes(packet[packet.len() - 8..].try_into().unwrap());
        if self.last_nonce.is_some_and(|n| nonce <= n) {
            return Err(Error::Sequence);
        }
        let decoded = self
            .cipher
            .as_mut()
            .ok_or(Error::Epoch)?
            .decode_rtp_payload(packet)
            .map_err(|_| Error::Header)?;
        let h = *decoded.header();
        if h.ssrc != self.ssrc {
            return Err(Error::ForeignStream);
        }
        if h.payload_type != self.payload_type {
            return Err(Error::PayloadType);
        }
        if self.next_seq.is_some_and(|seq| seq != h.sequence_number) {
            return Err(Error::Sequence);
        }
        let payload = decoded.payload();
        if payload.is_empty() || payload.len() % 4 != 0 {
            return Err(Error::Nal);
        }
        let frames = payload.len() / 4;
        let pts = self.timeline.advance(h.timestamp, frames)?;
        let offset_ns = (u128::from(self.frames) * 1_000_000_000) / u128::from(self.format.rate);
        let source_ns = self.anchor.source_timestamp.as_nanos() + i128::try_from(offset_ns).map_err(|_| Error::Clock)?;
        let mapped = checked_remote_pts(self.clock.as_ref(), NtpU64::from_monotonic_nanos(source_ns).0, now, self.max_age)?;
        // Never stretch/retime an existing timeline on an abrupt clock
        // adjustment. A new stream requires a new authenticated anchor.
        if mapped
            .saturating_duration_since(pts)
            .max(pts.saturating_duration_since(mapped))
            > Duration::from_millis(20)
        {
            return Err(Error::Clock);
        }
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(payload.len() / 2)
            .map_err(|_| Error::Budget)?;
        for pair in payload.chunks_exact(2) {
            samples.push(match self.order {
                PcmByteOrder::BigEndian => i16::from_be_bytes([pair[0], pair[1]]),
                PcmByteOrder::LittleEndian => i16::from_le_bytes([pair[0], pair[1]]),
            });
        }
        self.handoff.push(pts, samples, now)?;
        self.last_nonce = Some(nonce);
        self.next_seq = Some(h.sequence_number.wrapping_add(1));
        self.frames = self.frames.checked_add(frames as u64).ok_or(Error::Clock)?;
        Ok(())
    }
    pub fn deliver_due(&mut self, now: Instant, write: impl FnOnce(u64, &TimedPcm) -> Result<(), Error>) -> Result<bool, Error> {
        self.tick(now)?;
        let result = self.handoff.deliver_due(now, write);
        if result.is_err() {
            self.revoke();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::{Authority, AuthorityPublisher, Eligibility};
    use catplay_carplay::{clock::MediaClock, rtp::RtpHeader};
    const KEY: [u8; 32] = [13; 32];
    struct Clock(Instant);
    impl MediaClock for Clock {
        fn is_synchronized(&self) -> bool {
            true
        }
        fn decode_remote(&self, p: NtpU64) -> Option<Instant> {
            self.0
                .checked_add(Duration::from_nanos(u64::try_from(p.as_nanos()).ok()?))
        }
        fn decode_local(&self, p: NtpU64) -> Instant {
            self.decode_remote(p).unwrap()
        }
        fn encode_local(&self, p: Instant) -> NtpU64 {
            NtpU64::from_monotonic_nanos(p.saturating_duration_since(self.0).as_nanos() as i128)
        }
        fn encode_remote(&self, p: Instant) -> Option<NtpU64> {
            Some(self.encode_local(p))
        }
    }
    fn fixture(now: Instant) -> (AuthorityPublisher, NativeAudioIngress, RtpChaChaDecoder, AuthorityReader) {
        let (tx, rx) = AuthorityPublisher::new(
            Authority {
                epoch: 7,
                observed_at: now,
                eligibility: Eligibility::Eligible,
            },
            now,
        )
        .unwrap();
        let format = PcmFormat { rate: 48000, channels: 2 };
        let input = NativeAudioIngress::new(
            KEY,
            5,
            42,
            96,
            format,
            format,
            PcmByteOrder::BigEndian,
            AudioAnchor {
                rtp_timestamp: u32::MAX,
                source_timestamp: NtpU64::ZERO,
            },
            Box::new(Clock(now)),
            rx.clone(),
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        (tx, input, RtpChaChaDecoder::new(KEY, 5, false), rx)
    }
    fn wire(c: &mut RtpChaChaDecoder, seq: u16, ts: u32) -> Vec<u8> {
        let mut buf = [0; 64];
        buf[12..16].copy_from_slice(&[0x7f, 0xff, 0x80, 0]);
        c.encode_rtp_payload_in_place(
            &mut buf,
            4,
            &RtpHeader {
                version: 2,
                padding: false,
                extension: false,
                csrc_count: 0,
                marker: false,
                payload_type: 96,
                sequence_number: seq,
                timestamp: ts,
                ssrc: 42,
            },
        )
        .unwrap()
        .to_vec()
    }
    #[test]
    fn actual_cipher_pcm_wrap_and_revocation() {
        let now = Instant::now();
        let (mut auth, mut input, mut c, _) = fixture(now);
        input
            .ingest(&mut wire(&mut c, 65535, u32::MAX), now)
            .unwrap();
        assert_eq!(
            input.deliver_due(now, |epoch, p| {
                assert_eq!(epoch, 7);
                assert_eq!(p.samples(), &[32767, -32768]);
                Ok(())
            }),
            Ok(true)
        );
        let next = now + Duration::from_nanos(20833);
        input.ingest(&mut wire(&mut c, 0, 0), next).unwrap();
        auth.revoke();
        assert_eq!(input.deliver_due(next, |_, _| panic!("revoked")), Err(Error::Permission));
        assert!(input.terminal());
    }
    #[test]
    fn actual_udp_bridge_transfers_and_revokes_both_directions() {
        use crate::airplay_audio_bridge::NativeAudioBridge;
        use crate::airplay_audio_output::{CarAudioAnchor, NativeAudioOutput};
        use catplay_carplay::screen::rx::MediaPeerBinding;
        use std::net::UdpSocket;
        let now = Instant::now();
        let (auth, input, mut sender, reader) = fixture(now);
        let format = input.format();
        let car = UdpSocket::bind("127.0.0.1:0").unwrap();
        car.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let output_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let car_addr = car.local_addr().unwrap();
        output_socket.connect(car_addr).unwrap();
        let output_binding = MediaPeerBinding::new(output_socket.local_addr().unwrap(), car_addr).unwrap();
        let output = NativeAudioOutput::adopt(
            output_socket,
            output_binding,
            car_addr,
            [9; 32],
            11,
            format,
            CarAudioAnchor {
                pts: now,
                sample_time: 300,
            },
            0,
            96,
            reader,
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        let input_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let phone_addr = phone.local_addr().unwrap();
        input_socket.connect(phone_addr).unwrap();
        let local = input_socket.local_addr().unwrap();
        phone.connect(local).unwrap();
        let binding = MediaPeerBinding::new(local, phone_addr).unwrap();
        let mut bridge = NativeAudioBridge::adopt(input_socket, binding, phone_addr, input, output).unwrap();
        phone.send(&wire(&mut sender, 65535, u32::MAX)).unwrap();
        let deadline = now + Duration::from_millis(60);
        loop {
            if bridge.poll().unwrap().sent {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut bytes = [0; 1500];
        let len = car.recv(&mut bytes).unwrap();
        let mut decoder = RtpChaChaDecoder::new([9; 32], 11, true);
        let packet = decoder.decode_rtp_payload(&mut bytes[..len]).unwrap();
        assert_eq!(packet.header().timestamp, 300);
        assert_eq!(packet.payload(), &[0x7f, 0xff, 0x80, 0]);
        drop(auth);
        assert_eq!(bridge.poll(), Err(Error::Permission));
        assert!(bridge.terminal());
    }

    #[test]
    fn mismatched_sample_anchors_rejected_before_any_media() {
        use crate::airplay_audio_bridge::NativeAudioBridge;
        use crate::airplay_audio_output::{CarAudioAnchor, NativeAudioOutput};
        use catplay_carplay::screen::rx::MediaPeerBinding;
        use std::net::UdpSocket;
        let now = Instant::now();
        let (_auth, input, _, reader) = fixture(now);
        let format = input.format();
        let car = UdpSocket::bind("127.0.0.1:0").unwrap();
        let out = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = car.local_addr().unwrap();
        out.connect(peer).unwrap();
        let binding = MediaPeerBinding::new(out.local_addr().unwrap(), peer).unwrap();
        let output = NativeAudioOutput::adopt(
            out,
            binding,
            peer,
            [9; 32],
            11,
            format,
            CarAudioAnchor {
                pts: now + Duration::from_millis(1),
                sample_time: 300,
            },
            0,
            96,
            reader,
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        let inp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = phone.local_addr().unwrap();
        inp.connect(peer).unwrap();
        let binding = MediaPeerBinding::new(inp.local_addr().unwrap(), peer).unwrap();
        assert!(matches!(
            NativeAudioBridge::adopt(inp, binding, peer, input, output),
            Err(Error::Permission)
        ));
        car.set_nonblocking(true).unwrap();
        assert_eq!(car.recv(&mut [0; 64]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
    #[test]
    fn replay_and_authenticated_timestamp_tamper_are_terminal() {
        let now = Instant::now();
        let (_auth, mut input, mut c, _) = fixture(now);
        let packet = wire(&mut c, 0, u32::MAX);
        input.ingest(&mut packet.clone(), now).unwrap();
        assert_eq!(input.ingest(&mut packet.clone(), now), Err(Error::Sequence));
        assert!(input.terminal());
        let (_auth, mut input, mut c, _) = fixture(now);
        let mut packet = wire(&mut c, 0, u32::MAX);
        packet[4] ^= 1;
        assert_eq!(input.ingest(&mut packet, now), Err(Error::Header));
        assert!(input.terminal());
    }
}
