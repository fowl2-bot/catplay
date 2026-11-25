//! A single writer transport negotiated by the transmitter. A shutdown-only
//! duplicate FD permits both the transmitter and lease holder to revoke it.
//! Closing a TCP connection is not evidence of head-unit display blanking.
use crate::{
    carplay_tx::AirPlayRtspClient,
    clock::MediaClockBox,
    msg::{StreamType, TeardownPayload},
    rtsp_frame::{RtspError, RtspResult},
    screen::ScreenFrameCodec,
};
use catplay_util::{EventSleeper, LazyAsync};
use std::{
    net::{Shutdown, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct Shared {
    shutdown: TcpStream,
    released: AtomicBool,
    client: Option<AirPlayRtspClient>,
}
impl Shared {
    fn close(&self) {
        let _ = self.shutdown.shutdown(Shutdown::Both);
    }
}

/// Transmitter-side ownership. Retained until RTSP TEARDOWN succeeds.
pub(super) struct ExclusiveScreenState {
    pub(super) uuid: String,
    // None means SETUP may have reached the peer but is not completed.
    shared: Option<Arc<Shared>>,
    teardown: Option<LazyAsync<RtspResult<()>>>,
}
impl ExclusiveScreenState {
    pub(super) fn pending(uuid: String) -> Self {
        Self {
            uuid,
            shared: None,
            teardown: None,
        }
    }
    pub(super) fn released(&self) -> bool {
        self.shared
            .as_ref()
            .is_none_or(|s| s.released.load(Ordering::Acquire))
    }
    /// Poll the same request to completion across cancelled drain calls.
    /// Failed teardown is sticky: never clear the screen reservation.
    pub(super) async fn drain(&mut self, client: AirPlayRtspClient) -> RtspResult<()> {
        if !self.released() {
            return Err(RtspError::StreamConflict(StreamType::Screen));
        }
        let task = self.teardown.get_or_insert_with(|| {
            let uuid = self.uuid.clone();
            LazyAsync::new(move || async move {
                client
                    .teardown(TeardownPayload::screen(StreamType::Screen, &uuid))
                    .await
            })
        });
        if !task.is_ready() {
            task.sleep().await;
        }
        task.as_ref().clone().ok_or(RtspError::Closed)?
    }

    pub(super) fn attach(&mut self, socket: &TcpStream, client: Option<AirPlayRtspClient>) -> std::io::Result<ExclusiveScreenLease> {
        if self.shared.is_some() || self.teardown.is_some() {
            return Err(std::io::Error::other("screen already leased"));
        }
        let shared = Arc::new(Shared {
            shutdown: socket.try_clone()?,
            released: AtomicBool::new(false),
            client,
        });
        self.shared = Some(shared.clone());
        Ok(ExclusiveScreenLease { shared })
    }
}
impl Drop for ExclusiveScreenState {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            s.close();
            s.released.store(true, Ordering::Release);
        }
    }
}

/// Release shuts down the actual stream before allowing RTSP teardown.
/// Not cloneable. The other socket handle is shutdown-only.
pub struct ExclusiveScreenLease {
    shared: Arc<Shared>,
}
impl ExclusiveScreenLease {
    pub fn is_live(&self) -> bool {
        !self.shared.released.load(Ordering::Acquire)
            && self
                .shared
                .client
                .as_ref()
                .is_some_and(|client| !client.is_closed())
    }
    pub(super) fn matches_client(&self, client: &AirPlayRtspClient) -> bool {
        self.is_live()
            && self
                .shared
                .client
                .as_ref()
                .is_some_and(|c| c.same_session(client))
    }
}
impl Drop for ExclusiveScreenLease {
    fn drop(&mut self) {
        self.shared.close();
        self.shared.released.store(true, Ordering::Release);
    }
}

/// No proxy, independent writer task or inherited cipher counter.
pub struct ExclusiveScreenTransport {
    pub socket: TcpStream,
    pub codec: ScreenFrameCodec,
    pub clock: MediaClockBox,
    pub lease: ExclusiveScreenLease,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener},
        time::Duration,
    };
    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tx = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (rx, _) = l.accept().unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        (tx, rx)
    }
    #[test]
    fn lease_release_shuts_down_stream_before_releasing_state() {
        let (mut tx, mut rx) = pair();
        let mut state = ExclusiveScreenState::pending("test".into());
        assert!(state.released());
        let lease = state.attach(&tx, None).unwrap();
        assert!(!state.released());
        assert!(state.attach(&tx, None).is_err());
        drop(lease);
        assert!(state.released());
        assert_eq!(rx.read(&mut [0; 1]).unwrap(), 0);
        assert!(tx.write_all(&[1]).is_err());
    }
    #[test]
    fn transmitter_drop_revokes_even_if_lease_survives() {
        let (mut tx, mut rx) = pair();
        let mut state = ExclusiveScreenState::pending("test".into());
        let _lease = state.attach(&tx, None).unwrap();
        drop(state);
        assert_eq!(rx.read(&mut [0; 1]).unwrap(), 0);
        assert!(tx.write_all(&[1]).is_err());
    }
}
