use std::{io, net::SocketAddr, sync::Arc};

use catplay_bonjour::{Bonjour, BonjourEntryHandle, BonjourType, RegistrationStatus};
use catplay_hap::HomekitStorageRef;
use catplay_mfi::MfiDeficeRef;
use catplay_tokio::TcpServer;
use catplay_util::AsyncShutdown;
use log::debug;
use macaddr::MacAddr6;

use crate::{
    carplay_rx::{
        AirPlayReceiverProfile, AirPlayReceiverSink, AirPlayReceiverSinkCallback,
        sink::{AirPlayReceiver, AirPlayServerShared, CarPlayInviter},
    },
    common::AirPlayBonjourEntry,
    rtsp_session::RtspReceiver,
};

pub struct AirPlayServer {
    port: u16,
    mac_addr: MacAddr6,
    iface: String,
    homekit: HomekitStorageRef,
    mfi: Option<MfiDeficeRef>,

    bonjour_entry: Option<BonjourEntryHandle>,
    bonjour: Option<Bonjour>,
    inviter: Option<CarPlayInviter>,

    listener_handle: Option<TcpServer<RtspReceiver<AirPlayReceiver>>>,
    // The exact scoped address set the active listener is bound to. Empty when
    // the platform binds by interface name rather than per address.
    bound_addresses: Vec<SocketAddr>,
    shared: AirPlayServerShared,
    sink: AirPlayReceiverSinkCallback,
    profile: AirPlayReceiverProfile,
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
            mac_addr,
            iface: iface.into(),
            homekit,
            mfi,
            bonjour_entry: None,
            bonjour: None,
            inviter: None,
            listener_handle: None,
            bound_addresses: Vec::new(),
            shared,
            profile,
            sink: Arc::new(move || Box::new((sink)())),
        }
    }

    pub async fn bind(&mut self) -> io::Result<()> {
        debug!("Bind called with addr {}:{}", self.iface, self.port);
        let homekit = self.homekit.clone();
        let mfi = self.mfi.clone();
        let shared = self.shared.clone();

        let callback = self.sink.clone();
        let iface = self.iface.clone();
        let profile = self.profile;
        let mac_addr = self.mac_addr;

        let factory = move |peer| {
            debug!("Accepted connection from peer {peer:?}");
            let sink = (callback)();

            let session = AirPlayReceiver::new(&iface, mac_addr, homekit.clone(), mfi.clone(), shared.clone(), sink, profile);

            RtspReceiver::new(session)
        };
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

    /// The exact scoped address set the active listener is bound to. Empty when
    /// the platform binds by interface name rather than per address.
    pub fn bound_addresses(&self) -> &[SocketAddr] {
        &self.bound_addresses
    }

    pub fn start_advertise(&mut self) -> io::Result<()> {
        let bonjour = Bonjour::with_iface(&self.iface, BonjourType::Ipv6AndIpv4)?;
        let entry = AirPlayReceiver::bonjour(self.profile, self.homekit.clone(), self.mac_addr);
        let handle = bonjour.register::<AirPlayBonjourEntry>(entry, "carplay.local.", "carplay", self.port, &[])?;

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

    /// Explicit reannounce; returns whether backend actually reannounced.
    pub fn reannounce_advertisement(&self) -> Option<catplay_bonjour::ReannounceOutcome> {
        self.bonjour_entry.as_ref().map(|h| h.reannounce())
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
        self.inviter = Some(CarPlayInviter::with_target(bonjour, self.mac_addr, bonjour_entry.clone(), target_peer));
        true
    }

    pub fn stop_inviting(&mut self) {
        self.inviter = None;
    }
}

impl AsyncShutdown for AirPlayServer {
    async fn shutdown(&mut self) {
        self.stop_inviting();
        self.bonjour_entry.take();
        self.bonjour.take();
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
