//! Synchronous bounded car-facing PCM sender. Not a negotiated audio
//! lease: the control owner must supply a fresh, exclusive connected
//! socket and a verified car-side sample-clock anchor before using it.
use crate::airplay::{AudioTimeline, AuthorityReader, Error, PcmFormat, TimedPcm};
use catplay_carplay::{
    rtp::{RTP_HEADER_SIZE, RTP_PACKET_MAX, RTP_PACKET_OVERHEAD_CHACHA, RtpChaChaDecoder, RtpHeader},
    screen::rx::MediaPeerBinding,
};
use std::{
    net::{SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

/// Explicit correspondence between the shared monotonic presentation
/// timeline and the newly negotiated car audio sample domain.
pub struct CarAudioAnchor {
    pub pts: Instant,
    pub sample_time: u32,
}
pub struct NativeAudioOutput {
    socket: Option<UdpSocket>,
    lease: Option<catplay_carplay::carplay_tx::ExclusiveAudioLease>,
    cipher: Option<RtpChaChaDecoder>,
    authority: AuthorityReader,
    epoch: u64,
    format: PcmFormat,
    anchor: CarAudioAnchor,
    timeline: AudioTimeline,
    seq: u16,
    next: u32,
    ssrc: u32,
    payload_type: u8,
    max_age: Duration,
}
impl NativeAudioOutput {
    #[allow(clippy::too_many_arguments)]
    pub fn adopt(
        socket: UdpSocket,
        binding: MediaPeerBinding,
        peer: SocketAddr,
        secret: [u8; 32],
        stream_id: u64,
        format: PcmFormat,
        anchor: CarAudioAnchor,
        ssrc: u32,
        payload_type: u8,
        authority: AuthorityReader,
        now: Instant,
        max_age: Duration,
    ) -> Result<Self, Error> {
        PcmFormat::matched(format, format)?;
        if max_age.is_zero() || max_age > Duration::from_millis(100) || stream_id == 0 || payload_type > 127 || peer.port() == 0 {
            return Err(Error::Configuration);
        }
        if !socket
            .local_addr()
            .is_ok_and(|local| binding.matches(local, peer))
            || socket.peer_addr().ok() != Some(peer)
        {
            return Err(Error::Permission);
        }
        socket
            .set_nonblocking(true)
            .map_err(|_| Error::Permission)?;
        let epoch = authority.current(now)?.epoch;
        if now
            .saturating_duration_since(anchor.pts)
            .max(anchor.pts.saturating_duration_since(now))
            >= max_age
        {
            return Err(Error::Clock);
        }
        let timeline = AudioTimeline::new(format, anchor.sample_time, anchor.pts)?;
        let next = anchor.sample_time;
        Ok(Self {
            socket: Some(socket),
            lease: None,
            cipher: Some(RtpChaChaDecoder::new(secret, stream_id, false)),
            authority,
            epoch,
            format,
            anchor,
            timeline,
            seq: 0,
            next,
            ssrc,
            payload_type,
            max_age,
        })
    }
    /// Adopt the actual negotiated lease. Anchor interpretation remains
    /// the responsibility of the verified control owner.
    pub fn from_transport(
        transport: catplay_carplay::carplay_tx::ExclusiveAudioTransport,
        anchor: CarAudioAnchor,
        authority: AuthorityReader,
        now: Instant,
        max_age: Duration,
    ) -> Result<Self, Error> {
        use catplay_carplay::msg::AudioFormat;
        let rate = match transport.format() {
            AudioFormat::PCM_44100_STEREO => 44100,
            AudioFormat::PCM_48000_STEREO => 48000,
            _ => return Err(Error::Unsupported),
        };
        if max_age.is_zero() || max_age > Duration::from_millis(100) || !transport.is_live() {
            return Err(Error::Permission);
        }
        let (lease, _, _) = transport.into_parts();
        let format = PcmFormat { rate, channels: 2 };
        let epoch = authority.current(now)?.epoch;
        if now
            .saturating_duration_since(anchor.pts)
            .max(anchor.pts.saturating_duration_since(now))
            >= max_age
        {
            return Err(Error::Clock);
        }
        let timeline = AudioTimeline::new(format, anchor.sample_time, anchor.pts)?;
        let next = anchor.sample_time;
        Ok(Self {
            socket: None,
            lease: Some(lease),
            cipher: None,
            authority,
            epoch,
            format,
            anchor,
            timeline,
            seq: 0,
            next,
            ssrc: 0,
            payload_type: catplay_carplay::msg::StreamType::MainAudio as u8,
            max_age,
        })
    }
    pub(crate) fn anchor_pts(&self) -> Instant {
        self.anchor.pts
    }
    pub(crate) fn authority(&self) -> &AuthorityReader {
        &self.authority
    }
    pub(crate) fn matches_screen(&self, screen: &catplay_carplay::carplay_tx::ExclusiveScreenLease) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| lease.same_car_session(screen))
    }
    pub(crate) fn has_exclusive_lease(&self) -> bool {
        self.lease.as_ref().is_some_and(|lease| lease.is_live())
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn terminal(&self) -> bool {
        self.socket.is_none() && self.lease.as_ref().is_none_or(|l| !l.is_live())
    }
    pub fn revoke(&mut self) {
        self.socket.take();
        self.cipher.take();
        self.lease.take();
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        if self.terminal()
            || !self
                .authority
                .current(now)
                .is_ok_and(|a| a.epoch == self.epoch)
        {
            self.revoke();
            return Err(Error::Permission);
        }
        Ok(())
    }
    /// One bounded datagram per due block. WouldBlock is terminal, not
    /// an unbounded retry/queue or a silent timeline discontinuity.
    pub fn write(&mut self, epoch: u64, block: &TimedPcm) -> Result<(), Error> {
        self.write_guarded(epoch, block, || true)
    }
    pub(crate) fn write_guarded(&mut self, epoch: u64, block: &TimedPcm, allow: impl Fn() -> bool) -> Result<(), Error> {
        let result = self.write_inner(epoch, block, allow);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    fn write_inner(&mut self, epoch: u64, block: &TimedPcm, allow: impl Fn() -> bool) -> Result<(), Error> {
        let now = Instant::now();
        self.tick(now)?;
        if !allow() {
            return Err(Error::Permission);
        }
        if epoch != self.epoch {
            return Err(Error::Epoch);
        }
        if block.pts > now || now.saturating_duration_since(block.pts) >= self.max_age || block.pts < self.anchor.pts {
            return Err(Error::Clock);
        }
        let samples = block.samples();
        let len = samples.len().checked_mul(2).ok_or(Error::Budget)?;
        if len == 0 || len % 4 != 0 || len > RTP_PACKET_MAX - RTP_PACKET_OVERHEAD_CHACHA {
            return Err(Error::Budget);
        }
        let frames = samples.len() / 2;
        let expected = self.timeline.advance(self.next, frames)?;
        // The same cumulative sample clock must drive both ingress and
        // egress; don't hide gaps or drift by retimestamping.
        if expected
            .saturating_duration_since(block.pts)
            .max(block.pts.saturating_duration_since(expected))
            > Duration::from_nanos(1)
        {
            return Err(Error::Timestamp);
        }
        let mut packet = [0u8; RTP_PACKET_MAX];
        for (sample, dst) in samples
            .iter()
            .zip(packet[RTP_HEADER_SIZE..RTP_HEADER_SIZE + len].chunks_exact_mut(2))
        {
            dst.copy_from_slice(&sample.to_be_bytes());
        }
        let header = RtpHeader {
            version: 2,
            padding: false,
            extension: false,
            csrc_count: 0,
            marker: false,
            payload_type: self.payload_type,
            sequence_number: self.seq,
            timestamp: self.next,
            ssrc: self.ssrc,
        };
        if let Some(lease) = self.lease.as_mut() {
            let authority = &self.authority;
            let max_age = self.max_age;
            lease
                .send_pcm(&mut packet, len, &header, || {
                    let now = Instant::now();
                    allow() && now.saturating_duration_since(block.pts) < max_age && authority.current(now).is_ok_and(|a| a.epoch == epoch)
                })
                .map_err(|_| Error::Permission)?;
        } else {
            let wire = self
                .cipher
                .as_mut()
                .ok_or(Error::Epoch)?
                .encode_rtp_payload_in_place(&mut packet, len, &header)
                .map_err(|_| Error::Header)?;
            // Actual syscall guard, independent of the ingress queue.
            self.tick(Instant::now())?;
            if Instant::now().saturating_duration_since(block.pts) >= self.max_age {
                return Err(Error::Clock);
            }
            if !allow() {
                return Err(Error::Permission);
            }
            let n = self
                .socket
                .as_ref()
                .ok_or(Error::Epoch)?
                .send(wire)
                .map_err(|_| Error::Budget)?;
            if n != wire.len() {
                return Err(Error::Budget);
            }
        }
        self.next = self.next.wrapping_add(frames as u32);
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }
    pub fn format(&self) -> PcmFormat {
        self.format
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::{AudioHandoff, Authority, AuthorityPublisher, Eligibility};
    use catplay_carplay::rtp::AsRtpPacket;
    const KEY: [u8; 32] = [4; 32];
    fn fixture(now: Instant) -> (AuthorityPublisher, AudioHandoff, NativeAudioOutput, UdpSocket) {
        let (publisher, reader) = AuthorityPublisher::new(
            Authority {
                epoch: 5,
                observed_at: now,
                eligibility: Eligibility::Eligible,
            },
            now,
        )
        .unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = rx.local_addr().unwrap();
        tx.connect(peer).unwrap();
        let binding = MediaPeerBinding::new(tx.local_addr().unwrap(), peer).unwrap();
        let format = PcmFormat { rate: 48000, channels: 2 };
        let output = NativeAudioOutput::adopt(
            tx,
            binding,
            peer,
            KEY,
            9,
            format,
            CarAudioAnchor {
                pts: now,
                sample_time: u32::MAX,
            },
            0,
            96,
            reader.clone(),
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        let q = AudioHandoff::new(format, reader, now, Duration::from_millis(75)).unwrap();
        (publisher, q, output, rx)
    }
    #[test]
    fn actual_udp_cipher_pcm_wrap_and_stop() {
        let now = Instant::now();
        let (mut auth, mut q, mut out, rx) = fixture(now);
        let mut decoder = RtpChaChaDecoder::new(KEY, 9, true);
        for (i, ts) in [(0, u32::MAX), (1, 0)] {
            let pts = now + Duration::from_nanos(i * 20833);
            q.push(pts, vec![32767, -32768], Instant::now()).unwrap();
            while Instant::now() < pts {
                std::thread::yield_now();
            }
            assert_eq!(q.deliver_due(Instant::now(), |epoch, p| out.write(epoch, p)), Ok(true));
            let mut buf = [0; RTP_PACKET_MAX];
            let len = rx.recv(&mut buf).unwrap();
            let packet = decoder.decode_rtp_payload(&mut buf[..len]).unwrap();
            assert_eq!(packet.header().timestamp, ts);
            assert_eq!(packet.header().sequence_number, i as u16);
            assert_eq!(packet.payload(), &[0x7f, 0xff, 0x80, 0]);
        }
        auth.revoke();
        assert_eq!(out.tick(Instant::now()), Err(Error::Permission));
        assert!(out.terminal());
    }
    #[test]
    fn gap_revokes_without_output() {
        let now = Instant::now();
        let (_auth, mut q, mut out, rx) = fixture(now);
        let pts = now + Duration::from_millis(1);
        q.push(pts, vec![1, 2], now).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(q.deliver_due(Instant::now(), |epoch, p| out.write(epoch, p)), Err(Error::Timestamp));
        assert!(out.terminal());
        rx.set_nonblocking(true).unwrap();
        assert!(rx.recv(&mut [0; 64]).is_err());
    }
}
