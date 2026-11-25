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
        self.shared.lock().unwrap().is_none()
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
        if let Ok(mut s) = self.shared.lock() {
            s.take();
        }
    }
}
/// Sole write capability. Drop closes both UDP sockets and erases the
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
    /// Packet plaintext starts after the fixed RTP header. Check the
    /// caller's generation at the actual nonblocking send boundary.
    /// Any error closes the transport; retry requires fresh negotiation.
    pub fn send_pcm(&mut self, buf: &mut [u8], len: usize, header: &RtpHeader, allow: impl FnOnce() -> bool) -> RtspResult<()> {
        let mut shared = self.shared.lock().map_err(|_| RtspError::Closed)?;
        let result = (|| {
            let c = shared.as_mut().ok_or(RtspError::Closed)?;
            if c.client.is_closed() || len == 0 || len % 4 != 0 || len > RTP_PACKET_MAX - RTP_PACKET_OVERHEAD_CHACHA {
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
        if let Ok(mut s) = self.shared.lock() {
            s.take();
        }
    }
}
pub struct ExclusiveAudioTransport {
    pub lease: ExclusiveAudioLease,
    pub format: AudioFormat,
    /// Raw negotiated metadata, NOT a verified sample-clock anchor.
    pub response: StreamDescriptionResponse,
}
