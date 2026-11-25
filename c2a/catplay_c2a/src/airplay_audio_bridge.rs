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
            && !input.terminal()
            && !output.terminal();
        if !valid || socket.set_nonblocking(true).is_err() {
            input.revoke();
            output.revoke();
            return Err(Error::Permission);
        }
        Ok(Self {
            socket: Some(socket),
            input,
            output,
            scratch: [0; RTP_PACKET_MAX + 1],
        })
    }
    pub fn terminal(&self) -> bool {
        self.socket.is_none()
    }
    pub fn revoke(&mut self) {
        self.socket.take();
        self.input.revoke();
        self.output.revoke();
    }
    pub fn poll(&mut self) -> Result<AudioBridgePoll, Error> {
        let result = self.poll_inner();
        if result.is_err() {
            self.revoke();
        }
        result
    }
    fn poll_inner(&mut self) -> Result<AudioBridgePoll, Error> {
        self.input.tick(Instant::now())?;
        self.output.tick(Instant::now())?;
        // Drain one due packet before accepting a new one. Preserve
        // bounded work per poll even when the socket is flooded.
        let sent = self
            .input
            .deliver_due(Instant::now(), |epoch, block| self.output.write(epoch, block))?;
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
