//! Bounded SDP sessions and RFCOMM establishment. The controller owner is
//! responsible for admission, pairing and the lifetime of this listener.
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::Arc,
    time::Duration,
};

use macaddr::MacAddr6;
use tokio::{io::unix::AsyncFd, sync::Semaphore, task::JoinSet, time::timeout};

use super::{sdp, socket};
use crate::{BluetoothBackend, IAP_CHANNEL, IapConnection, backend_metrics, get_rfcomm_peer_mac};

const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SDP_SESSIONS: usize = 4;
const MAX_REQUESTS: usize = 64;

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Bluetooth transport deadline exceeded")
}

async fn serve(fd: OwnedFd, phone: bool) -> io::Result<()> {
    let fd = AsyncFd::new(fd)?;
    let mut server = sdp::Server::new(Some(phone));
    // One extra byte distinguishes oversized packets from valid MTU packets.
    let mut buf = [0; sdp::MTU + 1];
    timeout(SESSION_TIMEOUT, async {
        for _ in 0..MAX_REQUESTS {
            let n = socket::read_packet(&fd, &mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            if n > sdp::MTU {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized SDP request"));
            }
            socket::write_packet(&fd, &server.reply(&buf[..n])).await?;
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "SDP request limit exceeded"))
    })
    .await
    .map_err(|_| timed_out())?
}

pub struct Listener {
    local: MacAddr6,
    phone: bool,
    sdp: AsyncFd<OwnedFd>,
    rfcomm: AsyncFd<OwnedFd>,
}

impl Listener {
    pub fn bind(local: MacAddr6, phone: bool, security: u8) -> io::Result<Self> {
        Ok(Self {
            local,
            phone,
            sdp: socket::sdp_listener(local)?,
            rfcomm: socket::rfcomm_listener(local, IAP_CHANNEL as u8, security)?,
        })
    }

    pub fn set_security(&self, level: u8) -> io::Result<()> {
        socket::set_security(self.rfcomm.get_ref(), level)
    }

    pub async fn run(
        self,
        on_connection: impl Fn(IapConnection) -> bool + Send + Sync,
        admitted: impl Fn(MacAddr6) -> bool + Send + Sync,
    ) -> io::Result<()> {
        let permits = Arc::new(Semaphore::new(MAX_SDP_SESSIONS));
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                fd = socket::accept(&self.sdp) => {
                    let fd = fd?;
                    if let Ok(permit) = permits.clone().try_acquire_owned() {
                        let phone = self.phone;
                        sessions.spawn(async move {
                            let _permit = permit;
                            // Invalid or stalled clients must not take down the listener.
                            let _ = serve(fd, phone).await;
                        });
                    }
                }
                fd = socket::accept(&self.rfcomm) => {
                    let fd = match fd {
                        Ok(fd) => fd,
                        Err(error) => {
                            backend_metrics(BluetoothBackend::Kernel).record_connect_without_latency(false);
                            return Err(error);
                        }
                    };
                    let Ok(peer) = get_rfcomm_peer_mac(fd.as_raw_fd()) else {
                        backend_metrics(BluetoothBackend::Kernel).record_connect_without_latency(false);
                        continue;
                    };
                    if admitted(peer) && on_connection(IapConnection::new(false, fd, peer, self.local)) {
                        backend_metrics(BluetoothBackend::Kernel).record_connect_without_latency(true);
                    }
                    // Refused admissions did not complete an iAP2 session and are
                    // not counted as connect failures.
                }
                _ = sessions.join_next(), if !sessions.is_empty() => {}
            }
        }
    }
}

pub async fn connect(
    local: MacAddr6,
    peer: MacAddr6,
    remote_uuid: &str,
    security: u8,
) -> io::Result<IapConnection> {
    timeout(CONNECT_TIMEOUT, async {
        let fd = socket::sdp_connect(local, peer).await?;
        let mut discovery = sdp::Discovery::new(remote_uuid);
        let mut buf = [0; sdp::MTU + 1];
        let channel = loop {
            socket::write_packet(&fd, &discovery.request()?).await?;
            let n = socket::read_packet(&fd, &mut buf).await?;
            if n == 0 || n > sdp::MTU {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SDP response length"));
            }
            if let Some(channel) = discovery.receive(&buf[..n])? {
                break channel;
            }
        };
        drop(fd);
        let fd = socket::rfcomm_connect(local, peer, channel, security).await?;
        Ok(IapConnection::new(true, fd, peer, local))
    })
    .await
    .map_err(|_| timed_out())?
}
