//! Single-owner bounded audio socket bridge. No spawned writers or
//! pending UDP sends. Control negotiation and remote teardown belong
//! to the future exclusive-audio lease; never activate by default.
use crate::{airplay::Error, airplay_audio::NativeAudioIngress, airplay_audio_output::NativeAudioOutput};
use catplay_carplay::{rtp::RTP_PACKET_MAX, screen::rx::MediaPeerBinding};
use std::{
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    time::Instant,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioBridgePoll {
    pub received: bool,
    pub sent: bool,
}
pub struct NativeAudioBridge {
    socket: Option<UdpSocket>,
    control_socket: Option<UdpSocket>,
    control_trust: Option<catplay_carplay::carplay_rx::sink::MirrorControlTrust>,
    input: NativeAudioIngress,
    output: NativeAudioOutput,
    // One extra byte detects truncated over-limit UDP datagrams.
    scratch: [u8; RTP_PACKET_MAX + 1],
}
impl NativeAudioBridge {
    pub fn adopt(
        socket: UdpSocket,
        binding: MediaPeerBinding,
        peer: SocketAddr,
        mut input: NativeAudioIngress,
        mut output: NativeAudioOutput,
    ) -> Result<Self, Error> {
        let valid = socket
            .local_addr()
            .is_ok_and(|local| binding.matches(local, peer))
            && socket.peer_addr().ok() == Some(peer)
            && peer.port() != 0
            && input.authority().same_generation(output.authority())
            && input.epoch() == output.epoch()
            && input.format() == output.format()
            && input
                .anchor_pts()
                .saturating_duration_since(output.anchor_pts())
                .max(
                    output
                        .anchor_pts()
                        .saturating_duration_since(input.anchor_pts()),
                )
                <= std::time::Duration::from_nanos(1)
            && !input.terminal()
            && !output.terminal();
        if !valid || socket.set_nonblocking(true).is_err() {
            input.revoke();
            output.revoke();
            return Err(Error::Permission);
        }
        Ok(Self {
            socket: Some(socket),
            control_socket: None,
            control_trust: None,
            input,
            output,
            scratch: [0; RTP_PACKET_MAX + 1],
        })
    }
    /// Construct from a negotiated, single-use receiver offer. Anchor
    /// must be independently established in the verified sender domain.
    pub fn from_verified_transport(
        transport: catplay_carplay::carplay_rx::sink::VerifiedAudioTransport,
        output: NativeAudioOutput,
        anchor: crate::airplay_audio::AudioAnchor,
        ssrc: u32,
        now: Instant,
        max_age: std::time::Duration,
    ) -> Result<Self, Error> {
        use crate::{airplay::PcmFormat, airplay_audio::PcmByteOrder};
        use catplay_carplay::msg::AudioFormat;
        let (socket, control, binding, trust, secret, id, format, clock) = transport.into_parts();
        if !trust.valid() {
            return Err(Error::Permission);
        }
        let rate = match format {
            AudioFormat::PCM_44100_STEREO => 44100,
            AudioFormat::PCM_48000_STEREO => 48000,
            _ => return Err(Error::Unsupported),
        };
        let peer = socket.peer_addr().map_err(|_| Error::Permission)?;
        let input = NativeAudioIngress::new(
            secret,
            id,
            ssrc,
            catplay_carplay::msg::StreamType::MainAudio as u8,
            PcmFormat { rate, channels: 2 },
            output.format(),
            PcmByteOrder::BigEndian,
            anchor,
            clock,
            output.authority().clone(),
            now,
            max_age,
        )?;
        let mut bridge = Self::adopt(socket, binding, peer, input, output)?;
        bridge.control_socket = Some(control);
        bridge.control_trust = Some(trust);
        Ok(bridge)
    }
    /// Admission is tied to the exact video control and authority
    /// capabilities, plus a negotiated exclusive car audio lease.
    pub(crate) fn belongs_to(
        &self,
        control: &catplay_carplay::carplay_rx::sink::MirrorControlTrust,
        authority: &crate::airplay::AuthorityReader,
        epoch: u64,
    ) -> bool {
        !self.terminal()
            && self.output.has_exclusive_lease()
            && self.input.epoch() == epoch
            && self.input.authority().same_generation(authority)
            && self
                .control_trust
                .as_ref()
                .is_some_and(|t| t.valid() && t.same_session(control))
    }
    pub(crate) fn matches_screen(&self, screen: &catplay_carplay::carplay_tx::ExclusiveScreenLease) -> bool {
        !self.terminal() && self.output.matches_screen(screen)
    }
    pub(crate) fn tick(&mut self) -> Result<(), Error> {
        let result = (|| {
            if self.terminal() || self.control_trust.as_ref().is_some_and(|t| !t.valid()) {
                return Err(Error::Permission);
            }
            self.input.tick(Instant::now())?;
            self.output.tick(Instant::now())
        })();
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn terminal(&self) -> bool {
        self.socket.is_none()
    }
    pub fn revoke(&mut self) {
        self.socket.take();
        self.control_socket.take();
        self.control_trust.take();
        self.input.revoke();
        self.output.revoke();
    }
    pub fn poll(&mut self) -> Result<AudioBridgePoll, Error> {
        self.poll_guarded(|| true)
    }
    pub(crate) fn poll_guarded(&mut self, allow: impl Fn() -> bool) -> Result<AudioBridgePoll, Error> {
        let result = self.poll_inner(allow);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    fn poll_inner(&mut self, allow: impl Fn() -> bool) -> Result<AudioBridgePoll, Error> {
        self.tick()?;
        if !allow() {
            return Err(Error::Permission);
        }
        // Drain one due packet before accepting a new one. Preserve
        // bounded work per poll even when the socket is flooded.
        let sent = self.input.deliver_due(Instant::now(), |epoch, block| {
            if self.control_trust.as_ref().is_some_and(|t| !t.valid()) {
                return Err(Error::Permission);
            }
            self.output
                .write_guarded(epoch, block, || allow() && self.control_trust.as_ref().is_none_or(|t| t.valid()))
        })?;
        let received = match self
            .socket
            .as_ref()
            .ok_or(Error::Epoch)?
            .recv(&mut self.scratch)
        {
            Ok(n) if n <= RTP_PACKET_MAX => {
                self.input.ingest(&mut self.scratch[..n], Instant::now())?;
                true
            }
            Ok(_) => return Err(Error::Budget),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => false,
            Err(_) => return Err(Error::Header),
        };
        Ok(AudioBridgePoll { received, sent })
    }
}
impl Drop for NativeAudioBridge {
    fn drop(&mut self) {
        self.revoke();
    }
}
