//! Opt-in, single-use PCM offer from the restricted verified controller.
//! Exact UDP peer ports are mandatory; no opportunistic first-packet pinning.
use super::verified_mirror::MirrorControlTrust;
use crate::{
    clock::MediaClockBox,
    msg::{AudioFormat, AudioType, StreamDescriptionAudio, StreamDescriptionResponse, StreamType},
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::MediaPeerBinding,
};
use std::{
    net::{SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

pub struct VerifiedAudioOffer {
    transport: VerifiedAudioTransport,
    expires: Instant,
}
pub struct VerifiedAudioTransport {
    data: UdpSocket,
    control: UdpSocket,
    binding: MediaPeerBinding,
    trust: MirrorControlTrust,
    secret: [u8; 32],
    stream_id: u64,
    format: AudioFormat,
    clock: MediaClockBox,
}
impl VerifiedAudioTransport {
    /// Single-use negotiated capability. The control socket must remain
    /// owned by the same audio receiver until teardown.
    pub fn into_parts(
        self,
    ) -> (
        UdpSocket,
        UdpSocket,
        MediaPeerBinding,
        MirrorControlTrust,
        [u8; 32],
        u64,
        AudioFormat,
        MediaClockBox,
    ) {
        (
            self.data,
            self.control,
            self.binding,
            self.trust,
            self.secret,
            self.stream_id,
            self.format,
            self.clock,
        )
    }
}
impl VerifiedAudioOffer {
    pub(super) fn bind(
        local: SocketAddr,
        peer: SocketAddr,
        trust: MirrorControlTrust,
        secret: [u8; 32],
        desc: &StreamDescriptionAudio,
        clock: MediaClockBox,
    ) -> RtspResult<Self> {
        if !trust.valid() {
            return Err(RtspError::NotEncrypted);
        }
        if desc.stream_type != StreamType::MainAudio
            || desc.stream_connection_id == 0
            || !matches!(desc.audio_format, AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO)
            || !matches!(desc.audio_type, AudioType::Default | AudioType::Media)
            || !(32..=100).contains(&desc.audio_latency_ms)
            || desc.input
            || desc.audio_loopback.unwrap_or(false)
            || desc.vocoder_info.is_some()
            || desc.supports_rtp_packet_redundancy
            || desc.supports_high_accuracy_timestamps
            || desc.data_port.is_none_or(|p| p == 0)
            || desc.control_port.is_none_or(|p| p == 0)
            || desc.data_port == desc.control_port
        {
            return Err(RtspError::ProtocolViolation("unsupported verified PCM SETUP"));
        }
        let binding = MediaPeerBinding::new(local, peer).ok_or(RtspError::ProtocolViolation("invalid audio endpoints"))?;
        let mut local = local;
        local.set_port(0);
        let data = UdpSocket::bind(local)?;
        let control = UdpSocket::bind(local)?;
        let mut peer = peer;
        peer.set_port(desc.data_port.unwrap());
        data.connect(peer)?;
        peer.set_port(desc.control_port.unwrap());
        control.connect(peer)?;
        data.set_nonblocking(true)?;
        control.set_nonblocking(true)?;
        Ok(Self {
            transport: VerifiedAudioTransport {
                data,
                control,
                binding,
                trust,
                secret,
                stream_id: desc.stream_connection_id,
                format: desc.audio_format,
                clock,
            },
            expires: Instant::now() + Duration::from_secs(2),
        })
    }
    pub(super) fn response(&self) -> RtspResult<StreamDescriptionResponse> {
        Ok(StreamDescriptionResponse::new_audio(
            StreamType::MainAudio,
            self.transport.stream_id,
            self.transport.data.local_addr()?.port(),
            self.transport.control.local_addr()?.port(),
            false,
            false,
        ))
    }
    pub fn accept(self) -> RtspResult<VerifiedAudioTransport> {
        if !self.transport.trust.valid() || Instant::now() >= self.expires {
            return Err(RtspError::Closed);
        }
        Ok(self.transport)
    }
}
