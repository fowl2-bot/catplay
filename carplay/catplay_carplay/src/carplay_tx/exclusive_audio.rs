//! Exclusive PCM transport. The transmitter and lease share one socket
//! owner, never a duplicate writable UDP descriptor. A reservation
//! survives uncertain SETUP and cancelled/failed TEARDOWN.
use crate::{
    carplay_tx::AirPlayRtspClient,
    msg::{AudioFormat, StreamDescriptionResponse, StreamType, TeardownPayload},
    rtp::{RTP_PACKET_MAX, RTP_PACKET_OVERHEAD_CHACHA, RtpChaChaDecoder, RtpHeader},
    rtsp_frame::{RtspError, RtspResult},
};
use catplay_util::{EventSleeper, LazyAsync};
use std::{
    net::UdpSocket,
    sync::{Arc, Mutex},
};
struct Connected {
    data: UdpSocket,
    _control: UdpSocket,
    cipher: RtpChaChaDecoder,
    client: AirPlayRtspClient,
}
type Shared = Arc<Mutex<Option<Connected>>>;
pub(super) struct ExclusiveAudioState {
    shared: Shared,
    teardown: Option<LazyAsync<RtspResult<()>>>,
}
impl ExclusiveAudioState {
    pub(super) fn pending() -> Self {
        Self {
            shared: Arc::new(Mutex::new(None)),
            teardown: None,
        }
    }
    pub(super) fn released(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }
    pub(super) fn attach(
        &mut self,
        data: UdpSocket,
        control: UdpSocket,
        cipher: RtpChaChaDecoder,
        client: AirPlayRtspClient,
    ) -> RtspResult<ExclusiveAudioLease> {
        let mut shared = self.shared.lock().map_err(|_| RtspError::Closed)?;
        if shared.is_some() || self.teardown.is_some() {
            return Err(RtspError::StreamConflict(StreamType::MainAudio));
        }
        *shared = Some(Connected {
            data,
            _control: control,
            cipher,
            client,
        });
        Ok(ExclusiveAudioLease {
            shared: self.shared.clone(),
        })
    }
    pub(super) async fn drain(&mut self, client: AirPlayRtspClient) -> RtspResult<()> {
        if !self.released() {
            return Err(RtspError::StreamConflict(StreamType::MainAudio));
        }
        let task = self.teardown.get_or_insert_with(|| {
            LazyAsync::new(move || async move {
                client
                    .teardown(TeardownPayload::new(&[StreamType::MainAudio]))
                    .await
            })
        });
        if !task.is_ready() {
            task.sleep().await;
        }
        task.as_ref().clone().ok_or(RtspError::Closed)?
    }
}
impl Drop for ExclusiveAudioState {
    fn drop(&mut self) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}
/// Sole write capability. Drop closes both UDP sockets and drops the
/// cipher before the transmitter may drain the reservation.
pub struct ExclusiveAudioLease {
    shared: Shared,
}
impl ExclusiveAudioLease {
    pub fn is_live(&self) -> bool {
        self.shared
            .lock()
            .is_ok_and(|s| s.as_ref().is_some_and(|c| !c.client.is_closed()))
    }
    /// Both leases must come from the same live car RTSP session.
    pub fn same_car_session(&self, screen: &super::ExclusiveScreenLease) -> bool {
        self.shared.lock().is_ok_and(|s| {
            s.as_ref()
                .is_some_and(|c| !c.client.is_closed() && screen.matches_client(&c.client))
        })
    }

    /// Packet plaintext starts after the fixed RTP header. Check the
    /// caller's generation at the actual nonblocking send boundary.
    /// Any error closes the transport; retry requires fresh negotiation.
    pub fn send_pcm(&mut self, buf: &mut [u8], len: usize, header: &RtpHeader, allow: impl FnOnce() -> bool) -> RtspResult<()> {
        let mut shared = self.shared.lock().map_err(|_| RtspError::Closed)?;
        let result = (|| {
            let c = shared.as_mut().ok_or(RtspError::Closed)?;
            if c.client.is_closed()
                || len == 0
                || len % 4 != 0
                || len > RTP_PACKET_MAX - RTP_PACKET_OVERHEAD_CHACHA
                || buf.len() < RTP_PACKET_OVERHEAD_CHACHA + len
                || header.version != 2
                || header.padding
                || header.extension
                || header.csrc_count != 0
                || header.payload_type != StreamType::MainAudio as u8
            {
                return Err(RtspError::ProtocolViolation("invalid exclusive PCM packet"));
            }
            let packet = c.cipher.encode_rtp_payload_in_place(buf, len, header)?;
            if c.client.is_closed() || !allow() {
                return Err(RtspError::Closed);
            }
            if c.data.send(packet)? != packet.len() {
                return Err(RtspError::Closed);
            }
            Ok(())
        })();
        if result.is_err() {
            shared.take();
        }
        result
    }
}
impl Drop for ExclusiveAudioLease {
    fn drop(&mut self) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}
pub struct ExclusiveAudioTransport {
    lease: ExclusiveAudioLease,
    format: AudioFormat,
    /// Raw negotiated metadata, NOT a verified sample-clock anchor.
    response: StreamDescriptionResponse,
}

impl ExclusiveAudioTransport {
    pub(super) fn new(lease: ExclusiveAudioLease, format: AudioFormat, response: StreamDescriptionResponse) -> Self {
        Self { lease, format, response }
    }
    pub fn format(&self) -> AudioFormat {
        self.format
    }
    pub fn response(&self) -> &StreamDescriptionResponse {
        &self.response
    }
    pub fn is_live(&self) -> bool {
        self.lease.is_live()
    }
    pub fn matches_screen(&self, screen: &super::ExclusiveScreenLease) -> bool {
        self.lease.same_car_session(screen)
    }
    pub fn into_parts(self) -> (ExclusiveAudioLease, AudioFormat, StreamDescriptionResponse) {
        (self.lease, self.format, self.response)
    }
}
