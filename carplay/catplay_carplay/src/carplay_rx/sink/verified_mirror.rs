//! Restricted mirror control-to-media handoff, separate from legacy sinks.
use crate::{
    clock::MediaClockBox,
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::MediaPeerBinding,
};
use catplay_hap::HomekitStorageRef;
use std::{
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;
use uuid::Uuid;

struct Trust {
    store: HomekitStorageRef,
    controller: Uuid,
    key: [u8; 32],
    active: AtomicBool,
    _reservation: super::session_guard::RestrictedSessionGuard,
}

/// Read-only liveness capability, not a source of permission to display.
/// Pairing removal or replacement is terminal once observed.
#[derive(Clone)]
pub struct MirrorControlTrust(Arc<Trust>);
impl MirrorControlTrust {
    /// Exact control-session identity, not just controller identity.
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn valid(&self) -> bool {
        let valid = self.0.active.load(Ordering::Acquire) && self.0.store.find_paired_by_id(&self.0.controller) == Some(self.0.key);
        if !valid {
            self.0.active.store(false, Ordering::Release);
        }
        valid
    }
}
pub(super) struct MirrorControlOwner(MirrorControlTrust);
impl MirrorControlOwner {
    pub(super) fn new(
        store: HomekitStorageRef,
        controller: Uuid,
        key: [u8; 32],
        reservation: super::session_guard::RestrictedSessionGuard,
    ) -> RtspResult<Self> {
        // Pin the key actually used by PairVerify, not a later lookup.
        if store.find_paired_by_id(&controller) != Some(key) {
            return Err(RtspError::NotEncrypted);
        }
        Ok(Self(MirrorControlTrust(Arc::new(Trust {
            store,
            controller,
            key,
            active: AtomicBool::new(true),
            _reservation: reservation,
        }))))
    }
    pub(super) fn trust(&self) -> MirrorControlTrust {
        self.0.clone()
    }
}
impl Drop for MirrorControlOwner {
    fn drop(&mut self) {
        self.0.0.active.store(false, Ordering::Release);
    }
}

/// A single-use offer. The private listener is bound to the control
/// interface, not all interfaces. The source owner accepts once, with a
/// fixed deadline; no background tasks or unbounded retry loop.
pub struct VerifiedMirrorOffer {
    listener: TcpListener,
    binding: MediaPeerBinding,
    trust: MirrorControlTrust,
    secret: [u8; 32],
    stream_id: u64,
    clock: MediaClockBox,
    expires: tokio::time::Instant,
}
pub struct VerifiedMirrorTransport {
    socket: TcpStream,
    binding: MediaPeerBinding,
    trust: MirrorControlTrust,
    shared_secret: [u8; 32],
    stream_id: u64,
    clock: MediaClockBox,
}
impl VerifiedMirrorTransport {
    /// Consume the verified offer result. Callers cannot fabricate a
    /// VerifiedMirrorTransport from a cloned liveness capability.
    pub fn into_parts(self) -> (TcpStream, MediaPeerBinding, MirrorControlTrust, [u8; 32], u64, MediaClockBox) {
        (
            self.socket,
            self.binding,
            self.trust,
            self.shared_secret,
            self.stream_id,
            self.clock,
        )
    }
}
impl VerifiedMirrorOffer {
    pub(super) async fn bind(
        local: SocketAddr,
        peer: SocketAddr,
        trust: MirrorControlTrust,
        secret: [u8; 32],
        stream_id: u64,
        clock: MediaClockBox,
    ) -> RtspResult<Self> {
        if !trust.valid() || stream_id == 0 {
            return Err(RtspError::NotEncrypted);
        }
        let binding = MediaPeerBinding::new(local, peer).ok_or(RtspError::ProtocolViolation("invalid media endpoints"))?;
        let mut addr = local;
        addr.set_port(0);
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|_| RtspError::Closed)?;
        Ok(Self {
            listener,
            binding,
            trust,
            secret,
            stream_id,
            clock,
            expires: tokio::time::Instant::now() + Duration::from_secs(2),
        })
    }
    pub(super) fn port(&self) -> RtspResult<u16> {
        Ok(self
            .listener
            .local_addr()
            .map_err(|_| RtspError::Closed)?
            .port())
    }
    pub async fn accept(self) -> RtspResult<VerifiedMirrorTransport> {
        if !self.trust.valid() || tokio::time::Instant::now() >= self.expires {
            return Err(RtspError::Closed);
        }
        let (socket, peer) = tokio::time::timeout_at(self.expires, self.listener.accept())
            .await
            .map_err(|_| RtspError::Timeout)?
            .map_err(|_| RtspError::Closed)?;
        let socket = socket.into_std().map_err(|_| RtspError::Closed)?;
        if !self.trust.valid()
            || !socket
                .local_addr()
                .is_ok_and(|local| self.binding.matches(local, peer))
        {
            let _ = socket.shutdown(Shutdown::Both);
            return Err(RtspError::NotEncrypted);
        }
        Ok(VerifiedMirrorTransport {
            socket,
            binding: self.binding,
            trust: self.trust,
            shared_secret: self.secret,
            stream_id: self.stream_id,
            clock: self.clock,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TimingClient;
    use catplay_hap::HomekitStorageFile;
    fn owner() -> (HomekitStorageRef, Uuid, MirrorControlOwner) {
        let store = HomekitStorageFile::memory();
        let id = Uuid::from_bytes([1; 16]);
        store.add_paired(id, [2; 32]).unwrap();
        let owner = MirrorControlOwner::new(
            store.clone(),
            id,
            [2; 32],
            super::super::session_guard::AirPlayServerShared::new()
                .lock_restricted()
                .unwrap(),
        )
        .unwrap();
        (store, id, owner)
    }
    #[test]
    fn removed_pairing_is_terminal_and_replacement_cannot_pin() {
        let (store, id, owner) = owner();
        let trust = owner.trust();
        assert!(trust.valid());
        store.unpair(&id).unwrap();
        store.add_paired(id, [3; 32]).unwrap();
        assert!(!trust.valid());
        assert!(
            MirrorControlOwner::new(
                store.clone(),
                id,
                [2; 32],
                super::super::session_guard::AirPlayServerShared::new()
                    .lock_restricted()
                    .unwrap()
            )
            .is_err()
        );
        store.unpair(&id).unwrap();
        store.add_paired(id, [2; 32]).unwrap();
        assert!(!trust.valid());
    }
    #[tokio::test]
    async fn bound_offer_accepts_once_and_control_drop_revokes() {
        let (_, _, owner) = owner();
        let local = "127.0.0.1:123".parse().unwrap();
        let peer = "127.0.0.1:456".parse().unwrap();
        let (_, clock) = TimingClient::new();
        let offer = VerifiedMirrorOffer::bind(local, peer, owner.trust(), [3; 32], 4, clock.boxed())
            .await
            .unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", offer.port().unwrap()))
            .await
            .unwrap();
        let transport = offer.accept().await.unwrap();
        assert_eq!(transport.stream_id, 4);
        assert!(transport.trust.valid());
        drop(owner);
        assert!(!transport.trust.valid());
    }
    #[tokio::test]
    async fn wrong_source_address_is_rejected() {
        let (_, _, owner) = owner();
        let (_, clock) = TimingClient::new();
        let offer = VerifiedMirrorOffer::bind(
            "127.0.0.1:123".parse().unwrap(),
            "127.0.0.2:456".parse().unwrap(),
            owner.trust(),
            [3; 32],
            4,
            clock.boxed(),
        )
        .await
        .unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", offer.port().unwrap()))
            .await
            .unwrap();
        assert!(offer.accept().await.is_err());
    }
    #[tokio::test]
    async fn revoked_or_expired_offer_never_admits() {
        let (_, _, owner) = owner();
        let (_, clock) = TimingClient::new();
        let offer = VerifiedMirrorOffer::bind(
            "127.0.0.1:123".parse().unwrap(),
            "127.0.0.1:456".parse().unwrap(),
            owner.trust(),
            [3; 32],
            4,
            clock.boxed(),
        )
        .await
        .unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", offer.port().unwrap()))
            .await
            .unwrap();
        drop(owner);
        assert!(offer.accept().await.is_err());
        let (_, _, owner) = self::owner();
        let (_, clock) = TimingClient::new();
        let mut offer = VerifiedMirrorOffer::bind(
            "127.0.0.1:123".parse().unwrap(),
            "127.0.0.1:456".parse().unwrap(),
            owner.trust(),
            [3; 32],
            4,
            clock.boxed(),
        )
        .await
        .unwrap();
        offer.expires = tokio::time::Instant::now();
        assert!(offer.accept().await.is_err());
    }
}
