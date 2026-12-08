//! Experimental one-attempt wired projection lifecycle. No automatic USB
//! changes, pairing, driver changes, retries, or wireless advertisements.
use crate::{BoundHostIap2, host_ncm_linux::host_link_local};
use catplay_carplay::{
    carplay_rx::{
        AirPlayReceiverProfile, AirPlayReceiverSink,
        sink::{AirPlayServer, AirPlayServerShared},
    },
    common::AirPlayBonjourEntry,
};
use catplay_csm::msg::{CarPlayStartSession, CarPlayStartSessionWiredAttributes};
use catplay_hap::HomekitStorageRef;
use catplay_iap2_client::{CsmClient, CsmSessionStatus};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
use std::{
    io,
    net::{SocketAddr, SocketAddrV6},
    time::Duration,
};
use tokio::time::{Instant, sleep};

const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_millis(250);

fn fail(message: &'static str) -> io::Error {
    io::Error::other(message)
}

fn start_packet(addresses: &[SocketAddr], port: u16, ifindex: u32, identity: &AirPlayBonjourEntry) -> io::Result<CarPlayStartSession> {
    if addresses.is_empty()
        || port == 0
        || ifindex == 0
        || identity.deviceid.is_empty()
        || identity.srcvers.is_empty()
        || identity.pk.len() != 64
        || !identity.pk.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(fail("invalid wired start endpoint or identity"));
    }
    let mut ips = Vec::new();
    for address in addresses {
        match address {
            SocketAddr::V6(a) if a.ip().is_unicast_link_local() && a.scope_id() == ifindex && a.port() == port => {
                // Protocol requires no zone index, despite the scoped local bind.
                ips.push(a.ip().to_string());
            }
            _ => return Err(fail("unexpected bound wired address")),
        }
    }
    Ok(CarPlayStartSession {
        wired_attributes: Some(CarPlayStartSessionWiredAttributes { ip_address: ips }),
        port: u32::from(port),
        device_identifier: identity.deviceid.clone(),
        public_key: identity.pk.clone(),
        source_version: identity.srcvers.clone(),
        ..Default::default()
    })
}

impl BoundHostIap2 {
    /// Run one projection attempt until disconnect, an invalidated
    /// attachment, explicit availability withdrawal, or setup timeout.
    /// A fresh AirPlay session guard belongs to this attempt; the socket is
    /// scoped to the USB interface. AirPlay pairing/authentication is still
    /// performed by the existing receiver, not by the USB TLS connection.
    pub async fn run_projection<T: AirPlayReceiverSink>(
        self,
        port: u16,
        homekit: HomekitStorageRef,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.run_projection_until(port, homekit, sink, std::future::pending())
            .await
    }

    /// Stop cooperatively at a sleep boundary; never cancel a reconcile.
    pub async fn run_projection_until<T: AirPlayReceiverSink>(
        mut self,
        port: u16,
        homekit: HomekitStorageRef,
        sink: impl Fn() -> T + Send + Sync + 'static,
        stop: impl std::future::Future<Output = ()>,
    ) -> io::Result<()> {
        let mut server = None;
        let result = self
            .projection_loop(port, homekit, sink, &mut server, stop)
            .await;
        if let Some(mut s) = server {
            s.shutdown().await;
        }
        self.shutdown().await;
        result
    }

    async fn projection_loop<T: AirPlayReceiverSink>(
        &mut self,
        port: u16,
        homekit: HomekitStorageRef,
        sink: impl Fn() -> T + Send + Sync + 'static,
        server: &mut Option<AirPlayServer>,
        stop: impl std::future::Future<Output = ()>,
    ) -> io::Result<()> {
        if port == 0 {
            return Err(fail("wired receiver port must be explicit"));
        }
        let ncm = self.ncm().clone();
        let shared = AirPlayServerShared::new();
        let mut pending_sink = Some(sink);
        let mut started_at = None;
        let mut was_active = false;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let mut bound: Vec<SocketAddrV6> = Vec::new();
        tokio::pin!(stop);
        let mut previous = None;
        loop {
            self.revalidate()?;
            self.pipe
                .reconcile()
                .await
                .map_err(|_| fail("wired iAP2 transport failed"))?;
            let status = self.pipe.client_mut().status();
            if status.is_error() || status == CsmSessionStatus::Downgrade {
                return Err(fail("wired iAP2 session failed"));
            }
            let handshake = self.handshake()?;
            if previous != Some(handshake) {
                log::info!(
                    "Wired handshake: identified={} authenticated={} available={}",
                    handshake.identified,
                    handshake.authenticated,
                    handshake.available
                );
                previous = Some(handshake);
            }
            if let Some(s) = server.as_mut() {
                if !handshake.ready() || host_link_local(&ncm, port)? != bound {
                    return Err(fail("wired session readiness withdrawn or address changed"));
                }
                s.check_listener().await?;
                if shared.borrow().is_some() {
                    was_active = true;
                } else if was_active {
                    return Ok(());
                } else if started_at.is_some_and(|t: Instant| t.elapsed() >= SETUP_TIMEOUT) {
                    return Err(fail("phone did not start AirPlay before deadline"));
                }
            } else {
                if Instant::now() >= deadline {
                    return Err(fail("wired handshake or NCM readiness timed out"));
                }
                if handshake.ready() && status == CsmSessionStatus::Writable {
                    let addresses = host_link_local(&ncm, port)?;
                    if !addresses.is_empty() {
                        let mac = catplay_netif::find_mac_address(&ncm.name)?;
                        if mac == macaddr::MacAddr6::nil() {
                            return Err(fail("invalid NCM MAC address"));
                        }
                        let mut s = AirPlayServer::new(
                            port,
                            mac,
                            &ncm.name,
                            homekit.clone(),
                            Some(self.mfi.clone()),
                            shared.clone(),
                            AirPlayReceiverProfile::CarPlay,
                            pending_sink.take().unwrap(),
                        );
                        s.bind_wired_ipv6(&addresses, ncm.ifindex)?;
                        // From this point own the listener even if later setup fails.
                        *server = Some(s);
                        self.revalidate()?;
                        if host_link_local(&ncm, port)? != addresses || !self.handshake()?.ready() {
                            return Err(fail("wired endpoint changed before start"));
                        }
                        let s = server.as_mut().unwrap();
                        s.check_listener().await?;
                        let packet = start_packet(s.bound_addresses(), port, ncm.ifindex, &s.endpoint_identity())?;
                        self.pipe
                            .client_mut()
                            .handle()
                            .send(&packet)
                            .map_err(|_| fail("cannot enqueue wired start"))?;
                        bound = addresses;
                        started_at = Some(Instant::now());
                        log::info!("Wired CarPlay start enqueued");
                    }
                }
            }
            // Reconcile must not be cancelled; only sleep is selected.
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(()),
                _ = self.pipe.sleep() => {},
                _ = sleep(TICK) => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn start_packet_uses_bound_scope_and_same_identity() {
        let identity = AirPlayBonjourEntry {
            deviceid: "02:00:00:00:00:01".into(),
            pk: "ab".repeat(32),
            srcvers: "1.0".into(),
            ..Default::default()
        };
        let address: SocketAddr = "[fe80::1234%7]:7000".parse().unwrap();
        let packet = start_packet(&[address], 7000, 7, &identity).unwrap();
        assert_eq!(packet.wired_attributes.as_ref().unwrap().ip_address, ["fe80::1234"]);
        assert_eq!(packet.port, 7000);
        assert_eq!(packet.device_identifier, identity.deviceid);
        assert_eq!(packet.public_key, identity.pk);
        assert!(start_packet(&[address], 7000, 8, &identity).is_err());
        assert!(start_packet(&[address], 7001, 7, &identity).is_err());
        assert!(start_packet(&["[::1]:7000".parse().unwrap()], 7000, 7, &identity).is_err());
        assert!(start_packet(&[], 7000, 7, &identity).is_err());
        let registry = catplay_csm::decoder::CsmPacketRegistry::static_registry();
        assert!(
            registry.encode(&packet).is_ok(),
            "wired start must be encodable by the runtime registry"
        );
    }
}
