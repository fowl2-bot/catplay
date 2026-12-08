use std::{io, net::SocketAddr, sync::Arc};

use catplay_bonjour::{Bonjour, BonjourEntryHandle, BonjourType, RegistrationStatus};
use catplay_hap::{HomekitStorageRef, PairingRevocation};
use catplay_mfi::MfiDeficeRef;
use catplay_tokio::TcpServer;
use catplay_util::AsyncShutdown;
use log::debug;
use macaddr::MacAddr6;

use super::cp_inviter::{PhoneAdvertisement, PhoneDiscovery};

use crate::{
    carplay_rx::{
        AirPlayReceiverProfile, AirPlayReceiverSink, AirPlayReceiverSinkCallback,
        sink::{AirPlayReceiver, AirPlayServerShared, CarPlayInviter},
    },
    common::AirPlayBonjourEntry,
    rtsp_session::RtspReceiver,
};

/// Listener/discovery endpoint only. This does not establish a distinct
/// authenticated accessory identity or isolate phone admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AirPlayEndpoint {
    port: std::num::NonZeroU16,
    instance_name: String,
}

impl Default for AirPlayEndpoint {
    fn default() -> Self {
        Self { port: std::num::NonZeroU16::new(5000).unwrap(), instance_name: "carplay".into() }
    }
}

impl AirPlayEndpoint {
    pub fn new(port: u16, instance_name: &str) -> io::Result<Self> {
        let port = std::num::NonZeroU16::new(port)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "AirPlay port must be nonzero"))?;
        // Conservative single DNS-SD label; backend escaping and Unicode
        // normalization are not needed for these experimental endpoint names.
        if instance_name.is_empty() || instance_name.len() > 63
            || !instance_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || instance_name.starts_with('-') || instance_name.ends_with('-') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid AirPlay service instance label"));
        }
        Ok(Self { port, instance_name: instance_name.into() })
    }

    pub fn port(&self) -> u16 { self.port.get() }
    pub fn instance_name(&self) -> &str { &self.instance_name }
}

pub struct AirPlayServer {
    port: u16,
    instance_name: String,
    mac_addr: MacAddr6,
    iface: String,
    homekit: HomekitStorageRef,
    mfi: Option<MfiDeficeRef>,

    bonjour_entry: Option<BonjourEntryHandle>,
    bonjour: Option<Bonjour>,
    inviter: Option<CarPlayInviter>,
    phone_discovery: Option<PhoneDiscovery>,

    listener_handle: Option<TcpServer<RtspReceiver<AirPlayReceiver>>>,
    // The exact scoped address set the active listener is bound to. Empty when
    // the platform binds by interface name rather than per address.
    bound_addresses: Vec<SocketAddr>,
    shared: AirPlayServerShared,
    sink: AirPlayReceiverSinkCallback,
    profile: AirPlayReceiverProfile,
    pinned_controller: Option<(uuid::Uuid, [u8; 32], PairingRevocation)>,
    pinned_admission: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl AirPlayServer {
    pub fn new<T: AirPlayReceiverSink>(
        port: u16,
        mac_addr: MacAddr6,
        iface: &str,
        homekit: HomekitStorageRef,
        mfi: Option<MfiDeficeRef>,
        shared: AirPlayServerShared,
        profile: AirPlayReceiverProfile,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> Self {
        Self {
            port,
            instance_name: AirPlayEndpoint::default().instance_name,
            mac_addr,
            iface: iface.into(),
            homekit,
            mfi,
            bonjour_entry: None,
            bonjour: None,
            inviter: None,
            phone_discovery: None,
            listener_handle: None,
            bound_addresses: Vec::new(),
            shared,
            profile,
            pinned_controller: None,
            pinned_admission: None,
            sink: Arc::new(move || Box::new((sink)())),
        }
    }

    pub fn new_with_endpoint<T: AirPlayReceiverSink>(
        endpoint: &AirPlayEndpoint,
        mac_addr: MacAddr6,
        iface: &str,
        homekit: HomekitStorageRef,
        mfi: Option<MfiDeficeRef>,
        shared: AirPlayServerShared,
        profile: AirPlayReceiverProfile,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> Self {
        let mut server = Self::new(endpoint.port(), mac_addr, iface, homekit, mfi, shared, profile, sink);
        server.instance_name = endpoint.instance_name().into();
        server
    }

    /// Configure an experimental pre-enrolled CarPlay endpoint before binding.
    /// Retain the caller's original public identity across accepted sockets.
    /// This method does not start discovery or a listener.
    pub fn with_pinned_carplay_controller(mut self, controller: [u8; 16], key: [u8; 32]) -> io::Result<Self> {
        let controller = uuid::Uuid::from_bytes(controller);
        if self.profile != AirPlayReceiverProfile::CarPlay || controller.is_nil()
            || self.listener_handle.is_some() || self.bonjour.is_some()
            || self.homekit.find_paired_by_id(&controller) != Some(key) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pinned CarPlay enrollment"));
        }
        let enrollment = self.homekit.subscribe_revocation(&controller, &key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid pinned CarPlay enrollment"))?;
        self.pinned_controller = Some((controller, key, enrollment));
        Ok(self)
    }

    /// A candidate strict listener may be bound before its group commits.
    /// Reject sockets accepted before admission opens; do not defer them.
    pub fn with_pinned_admission(mut self, admission: impl Fn() -> bool + Send + Sync + 'static) -> io::Result<Self> {
        if self.pinned_controller.is_none() || self.listener_handle.is_some() || self.bonjour.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "admission gate requires an unbound pinned listener"));
        }
        self.pinned_admission = Some(Arc::new(admission));
        Ok(self)
    }

    pub async fn bind(&mut self) -> io::Result<()> {
        debug!("Bind called with addr {}:{}", self.iface, self.port);
        let factory = self.listener_factory();
        #[cfg(not(windows))]
        let listener = TcpServer::bind_iface(&self.iface, self.port, factory)?;
        #[cfg(windows)]
        let listener = {
            let addresses = catplay_netif::local_addresses(&self.iface, self.port)?;
            let mut listeners = Vec::new();
            for address in &addresses {
                let listener = std::net::TcpListener::bind(address)?;
                listener.set_nonblocking(true)?;
                listeners.push(listener);
            }
            self.bound_addresses = addresses;
            TcpServer::new_with_listeners(listeners, factory)?
        };
        self.listener_handle.replace(listener);

        Ok(())
    }

    fn listener_factory(&self) -> impl Fn(SocketAddr) -> RtspReceiver<AirPlayReceiver> + Send + Sync + 'static + use<> {
        let factory = self.session_factory();
        move |peer| RtspReceiver::new(factory(peer))
    }

    fn session_factory(&self) -> impl Fn(SocketAddr) -> AirPlayReceiver + Send + Sync + 'static + use<> {
        let homekit = self.homekit.clone();
        let mfi = self.mfi.clone();
        let shared = self.shared.clone();

        let callback = self.sink.clone();
        let iface = self.iface.clone();
        let profile = self.profile;
        let mac_addr = self.mac_addr;
        let pinned_controller = self.pinned_controller.clone();
        let pinned_admission = self.pinned_admission.clone();

        move |peer| {
            debug!("Accepted connection from peer {peer:?}");
            let sink = (callback)();

            let mut session = AirPlayReceiver::new(&iface, mac_addr, homekit.clone(), mfi.clone(), shared.clone(), sink, profile);
            if let Some((controller, key, enrollment)) = &pinned_controller {
                // Failure is intentionally represented by a closed strict
                // receiver, so revoked keys can never fall back to legacy.
                if pinned_admission.as_ref().is_some_and(|admit| !admit()) {
                    session.reject_pinned_carplay();
                } else if session.pin_carplay_controller_with_enrollment(*controller, *key, enrollment.clone()).is_err() {
                    debug!("Pinned CarPlay enrollment no longer valid");
                }
            }
            session
        }
    }

    /// Explicit wired host-mode listener. Do not fall back to IPv4, bind a
    /// wildcard address, or enable SO_REUSEPORT. Linux scopes link-local
    /// binds to their interface index. Keep the ordinary receiver unchanged.
    #[cfg(target_os = "linux")]
    pub fn bind_wired_ipv6(&mut self, addresses: &[std::net::SocketAddrV6], ifindex: u32) -> io::Result<()> {
        use std::collections::BTreeSet;
        if self.listener_handle.is_some() || self.port == 0 || addresses.is_empty() || ifindex == 0
            || addresses.iter().any(|a| !a.ip().is_unicast_link_local() || a.scope_id() != ifindex || a.port() != self.port)
            || addresses.iter().collect::<BTreeSet<_>>().len() != addresses.len()
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid wired listener address set"));
        }
        if self.iface.is_empty() || self.iface.contains('/') || self.iface == "." || self.iface == ".." {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid wired interface name"));
        }
        let index = std::fs::read_to_string(std::path::Path::new("/sys/class/net").join(&self.iface).join("ifindex"))?;
        if index.trim().parse::<u32>().ok() != Some(ifindex) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "wired interface index mismatch"));
        }
        let mut listeners = Vec::new();
        for address in addresses {
            let listener = std::net::TcpListener::bind(address)?;
            listener.set_nonblocking(true)?;
            listeners.push(listener);
        }
        let listener = TcpServer::new_with_listeners(listeners, self.listener_factory())?;
        self.bound_addresses = addresses.iter().copied().map(SocketAddr::V6).collect();
        self.listener_handle = Some(listener);
        Ok(())
    }

    /// Identity of the actual receiver, shared with Bonjour and RTSP.
    pub fn endpoint_identity(&self) -> AirPlayBonjourEntry {
        AirPlayReceiver::bonjour(self.profile, self.homekit.clone(), self.mac_addr)
    }

    pub async fn check_listener(&mut self) -> io::Result<()> {
        use catplay_util::EventReconciler;
        let listener = self.listener_handle.as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "AirPlay listener is not bound"))?;
        listener.reconcile().await.map_err(|err| io::Error::new(err.kind(), err.to_string()))
    }

    /// The exact scoped address set the active listener is bound to. Empty when
    /// the platform binds by interface name rather than per address.
    pub fn bound_addresses(&self) -> &[SocketAddr] {
        &self.bound_addresses
    }

    pub fn start_advertise(&mut self) -> io::Result<()> {
        let bonjour = Bonjour::with_iface(&self.iface, BonjourType::Ipv6AndIpv4)?;
        let entry = AirPlayReceiver::bonjour(self.profile, self.homekit.clone(), self.mac_addr);
        let handle = bonjour.register::<AirPlayBonjourEntry>(entry, "carplay.local.", &self.instance_name, self.port, &[])?;

        self.stop_inviting();
        self.phone_discovery.take();
        self.bonjour_entry.replace(handle);
        self.bonjour.replace(bonjour);

        debug!("AirPlayServer started advertising");
        Ok(())
    }

    /// Returns current Bonjour advertisement registration health.
    /// `None` means no advertisement was started.
    pub fn advertisement_status(&self) -> Option<RegistrationStatus> {
        self.bonjour_entry.as_ref().map(|h| h.registration_status())
    }

    /// Event-driven readiness and failure notifications for an active
    /// registration. Pending is not proof that advertising succeeded.
    /// Listener task health, including loss of its status sender.
    pub fn subscribe_listener(&self) -> Option<tokio::sync::watch::Receiver<Result<(), catplay_util::ArcBox<io::Error>>>> {
        self.listener_handle.as_ref().map(|listener| listener.subscribe_status())
    }

    pub fn subscribe_advertisement(&self) -> Option<tokio::sync::watch::Receiver<RegistrationStatus>> {
        self.bonjour_entry.as_ref().map(|h| h.subscribe_registration())
    }

    /// Explicit reannounce; returns whether backend actually reannounced.
    pub fn reannounce_advertisement(&self) -> Option<catplay_bonjour::ReannounceOutcome> {
        self.bonjour_entry.as_ref().map(|h| h.reannounce())
    }

    /// Start observation without sending invitations or selecting a phone.
    /// Reuse this watch when the invitation loop runs on the same interface.
    pub fn start_phone_observation(&mut self) -> bool {
        if self.phone_discovery.is_none() {
            let Some(bonjour) = self.bonjour.as_ref() else { return false; };
            self.phone_discovery = Some(PhoneDiscovery::new(bonjour));
        }
        true
    }

    /// DNS-SD hint only, never pairing or session admission evidence.
    pub fn phone_advertisement(&self, peer: MacAddr6) -> PhoneAdvertisement {
        self.phone_discovery.as_ref().map_or(PhoneAdvertisement::ObserverUnavailable, |watch| watch.status(peer))
    }

    pub fn start_inviting(&mut self) -> bool {
        self.start_inviting_to(None)
    }

    /// A pinned invitation uses the selected Bluetooth peer as a routing hint.
    /// This is not a substitute for authenticated session admission.
    pub fn start_inviting_to(&mut self, target_peer: Option<MacAddr6>) -> bool {
        let Some(bonjour) = self.bonjour.as_ref() else {
            return false;
        };
        let Some(bonjour_entry) = self.bonjour_entry.as_ref() else {
            return false;
        };

        if self.inviter.as_ref().is_some_and(|inviter| inviter.target_peer() == target_peer) {
            return true;
        }

        self.inviter.take();
        self.inviter = Some(match &self.phone_discovery {
            Some(discovery) => CarPlayInviter::with_discovery(bonjour, self.mac_addr, bonjour_entry.clone(), target_peer, discovery.clone()),
            None => CarPlayInviter::with_target(bonjour, self.mac_addr, bonjour_entry.clone(), target_peer),
        });
        true
    }

    /// Undo advertisement without releasing the bound listener.
    pub fn stop_advertising(&mut self) {
        self.stop_inviting();
        self.phone_discovery.take();
        self.bonjour_entry.take();
        self.bonjour.take();
    }

    pub fn stop_inviting(&mut self) {
        self.inviter = None;
    }
}

impl AsyncShutdown for AirPlayServer {
    async fn shutdown(&mut self) {
        self.stop_advertising();
        self.bound_addresses.clear();
        if let Some(mut listener) = self.listener_handle.take() {
            listener.shutdown().await;
        }
    }
}

impl Drop for AirPlayServer {
    fn drop(&mut self) {
        debug!("AirPlayServer was dropped!");
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    struct NullSink;
    impl catplay_util::AsyncShutdown for NullSink {}
    impl catplay_util::EventSleeper for NullSink {}
    impl catplay_util::EventReconciler for NullSink {
        type Error = crate::rtsp_frame::RtspError;
    }
    #[async_trait::async_trait]
    impl AirPlayReceiverSink for NullSink {}

    #[tokio::test]
    async fn candidate_admission_never_reopens_early_socket() {
        use crate::rtsp_frame::{HttpStatus, RtspError, RtspMethod, RtspRequest, RtspResponse};
        use crate::rtsp_session::RtspReceiverCallback;
        use std::sync::atomic::{AtomicBool, Ordering};
        let store = catplay_hap::HomekitStorageFile::memory();
        let id = uuid::Uuid::from_bytes([1;16]);
        store.add_paired(id, [2;32]).unwrap();
        let gate = Arc::new(AtomicBool::new(false));
        let admit = gate.clone();
        let server = AirPlayServer::new(5000, MacAddr6::default(), "fake", store,
            None, AirPlayServerShared::new(), AirPlayReceiverProfile::CarPlay, || NullSink)
            .with_pinned_carplay_controller(*id.as_bytes(), [2;32]).unwrap()
            .with_pinned_admission(move || admit.load(Ordering::Acquire)).unwrap();
        let factory = server.session_factory();
        let peer = "127.0.0.1:12345".parse().unwrap();
        let mut early = factory(peer);
        assert!(early.strict_control());
        gate.store(true, Ordering::Release);
        let req = RtspRequest::new(RtspMethod::Get, "/info");
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        assert_eq!(early.process_request(&req, &mut resp).await, Err(RtspError::Closed));
        assert!(factory(peer).process_request(&req, &mut resp).await.is_ok());
        gate.store(false, Ordering::Release);
        assert_eq!(factory(peer).process_request(&req, &mut resp).await, Err(RtspError::Closed));
    }

    #[tokio::test]
    async fn pinned_factory_rejects_replaced_key_instead_of_falling_back() {
        use crate::rtsp_frame::{HttpStatus, RtspError, RtspMethod, RtspRequest, RtspResponse};
        use crate::rtsp_session::RtspReceiverCallback;
        use catplay_hap::HomekitStorage;
        let store = catplay_hap::HomekitStorageFile::memory();
        let id = uuid::Uuid::from_bytes([1;16]);
        store.add_paired(id, [2;32]).unwrap();
        let server = AirPlayServer::new(5000, MacAddr6::default(), "fake", store.clone(),
            None, AirPlayServerShared::new(), AirPlayReceiverProfile::CarPlay, || NullSink)
            .with_pinned_carplay_controller(*id.as_bytes(), [2;32]).unwrap();
        let factory = server.session_factory();
        let peer = "127.0.0.1:12345".parse().unwrap();
        let mut good = factory(peer);
        assert!(good.strict_control());
        let req = RtspRequest::new(RtspMethod::Get, "/info");
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        assert!(good.process_request(&req, &mut resp).await.is_ok());
        store.add_paired(id, [3;32]).unwrap();
        // Restoration must not allow a newly accepted socket on the old listener.
        store.add_paired(id, [2;32]).unwrap();
        let mut rejected = factory(peer);
        assert!(rejected.strict_control());
        assert_eq!(rejected.process_request(&req, &mut resp).await, Err(RtspError::Closed));
    }

    #[test]
    fn endpoint_defaults_and_validation() {
        let default = AirPlayEndpoint::default();
        assert_eq!(default.port(), 5000);
        assert_eq!(default.instance_name(), "carplay");
        let other = AirPlayEndpoint::new(5001, "carplay-2").unwrap();
        assert_eq!(other.port(), 5001);
        assert_eq!(other.instance_name(), "carplay-2");
        assert!(AirPlayEndpoint::new(0, "carplay").is_err());
        for label in ["", ".", "a.b", "a/b", "a b", "-a", "a-", "a\\b", "é"] {
            assert!(AirPlayEndpoint::new(5000, label).is_err(), "{label}");
        }
        assert!(AirPlayEndpoint::new(5000, &"a".repeat(63)).is_ok());
        assert!(AirPlayEndpoint::new(5000, &"a".repeat(64)).is_err());
    }
}
