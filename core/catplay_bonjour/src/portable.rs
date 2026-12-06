#[cfg(any(test, feature = "mdns-sd"))]
use std::time::Duration;
use std::{collections::HashMap, io, net::IpAddr};

use crate::{BonjourMeta, BonjourType, interface::InterfaceSnapshot};

#[cfg(feature = "mdns-sd")]
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

#[cfg(feature = "mdns-sd")]
use log::{debug, info, warn};
#[cfg(feature = "mdns-sd")]
use tokio::sync::broadcast;

#[cfg(feature = "mdns-sd")]
use crate::{BackendEvent, MdnsBackend, ReannounceOutcome, RegistrationStatus, TrackedRegistration, backend::{RegistrationToken, is_terminal, mark_status}};

#[cfg(feature = "mdns-sd")]
const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(feature = "mdns-sd")]
const OBSERVED_TTL: Duration = Duration::from_secs(120);

pub(crate) fn split_fullname(fullname: &str) -> io::Result<(String, String)> {
    let fullname = fullname.trim_end_matches('.');
    let labels: Vec<_> = fullname.split('.').collect();
    let service = labels
        .iter()
        .position(|label| label.starts_with('_') && !label.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "service instance has no DNS-SD type label"))?;
    if service == 0 || service + 2 >= labels.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid DNS-SD service instance name"));
    }
    let instance = labels[..service].join(".");
    let service_type = format!("{}.", labels[service..].join("."));
    if instance.is_empty() || !service_type.ends_with(".local.") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only fully-qualified .local. DNS-SD names are supported",
        ));
    }
    Ok((instance, service_type))
}

fn fqdn(name: &str) -> io::Result<String> {
    if name.is_empty() || name.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty or NUL-containing DNS name"));
    }
    Ok(if name.ends_with('.') {
        name.to_string()
    } else {
        format!("{name}.")
    })
}

fn normalized_fullname(instance: &str, service_type: &str) -> io::Result<String> {
    Ok(format!("{}.{}", fqdn(instance)?.trim_end_matches('.'), fqdn(service_type)?))
}

/// Build metadata for a resolved peer. Resolved addresses are remote endpoints,
/// not addresses that must belong to the local adapter's address set. Callers
/// must first validate the receiving interface: the portable bridge checks each
/// mdns-sd `ScopedIp` name/index against the snapshot, and the native bridge uses
/// its per-family IFLIST gate. This function performs deterministic family
/// filtering and assigns link-local scope IDs from that validated snapshot.
#[allow(clippy::too_many_arguments)]
pub(crate) fn meta_from_service_parts(
    iface: String,
    fullname: &str,
    hostname: &str,
    port: u16,
    addresses: impl IntoIterator<Item = IpAddr>,
    txt: HashMap<String, String>,
    btype: BonjourType,
    snapshot: &InterfaceSnapshot,
) -> io::Result<BonjourMeta> {
    let fullname = fqdn(fullname)?;
    let hostname = fqdn(hostname)?;
    let (instance_name, service_type) = split_fullname(&fullname)?;
    let mut ips = addresses
        .into_iter()
        .filter(|ip| match ip {
            IpAddr::V4(ip) => btype != BonjourType::Ipv6 && !ip.is_unspecified() && !ip.is_multicast(),
            IpAddr::V6(ip) => btype != BonjourType::Ipv4 && !ip.is_unspecified() && !ip.is_multicast(),
        })
        .collect::<Vec<_>>();
    ips.sort_unstable();
    ips.dedup();
    if ips.is_empty() || port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "resolved service has no allowed address or a zero port",
        ));
    }
    let addrs = ips
        .iter()
        .map(|ip| snapshot.scoped_addr(*ip, port))
        .collect();
    Ok(BonjourMeta {
        iface,
        hostname,
        port,
        ips,
        addrs,
        txt,
        service_type,
        instance_name,
        fullname,
    })
}

pub(crate) fn validate_registration_meta(meta: &BonjourMeta) -> io::Result<()> {
    split_fullname(&meta.fullname)?;
    fqdn(&meta.hostname)?;
    if meta.instance_name.is_empty() || meta.fullname != normalized_fullname(&meta.instance_name, &meta.service_type)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "inconsistent Bonjour registration names",
        ));
    }
    Ok(())
}

#[cfg(feature = "mdns-sd")]
mod imp {
    use super::*;
    use mdns_sd::{IfKind, ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};

    fn mdns_io(error: mdns_sd::Error) -> io::Error {
        let kind = match &error {
            mdns_sd::Error::Again => io::ErrorKind::WouldBlock,
            mdns_sd::Error::DaemonShutdown => io::ErrorKind::BrokenPipe,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, error.to_string())
    }

    fn scoped_ip_matches_snapshot(scoped: &ScopedIp, snapshot: &InterfaceSnapshot, expected_index: u32) -> bool {
        match scoped {
            ScopedIp::V4(ip) => ip
                .interface_ids()
                .iter()
                .any(|id| id.name == snapshot.name && id.index == expected_index),
            ScopedIp::V6(ip) => {
                let id = ip.scope_id();
                id.name == snapshot.name && id.index == expected_index
            }
            _ => false,
        }
    }

    fn resolved_addresses(service: &ResolvedService, snapshot: &InterfaceSnapshot, btype: BonjourType) -> io::Result<Vec<IpAddr>> {
        let mut addresses = Vec::new();
        for scoped in service.get_addresses() {
            let ip = scoped.to_ip_addr();
            let (allowed, expected_index) = match ip {
                IpAddr::V4(ip) => (
                    btype != BonjourType::Ipv6 && !ip.is_unspecified() && !ip.is_multicast(),
                    snapshot.v4_index,
                ),
                IpAddr::V6(ip) => (
                    btype != BonjourType::Ipv4 && !ip.is_unspecified() && !ip.is_multicast(),
                    snapshot.v6_index,
                ),
            };
            if !allowed {
                continue;
            }
            let Some(expected_index) = expected_index.filter(|index| *index != 0) else {
                continue;
            };
            if scoped_ip_matches_snapshot(scoped, snapshot, expected_index) {
                addresses.push(ip);
            }
        }
        addresses.sort_unstable();
        addresses.dedup();
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "resolved service has no address observed on the pinned adapter",
            ));
        }
        Ok(addresses)
    }

    struct PortableObserved {
        meta: BonjourMeta,
        expires_at: Instant,
    }

    struct PortableInner {
        selector: String,
        btype: BonjourType,
        snapshot: Mutex<InterfaceSnapshot>,
        disabled: AtomicBool,
        daemon: Mutex<Option<ServiceDaemon>>,
        registrations: Mutex<HashMap<String, TrackedRegistration>>,
        observed: Mutex<HashMap<String, PortableObserved>>,
        browsers: Mutex<HashSet<String>>,
        event_tx: broadcast::Sender<BackendEvent>,
    }

    #[derive(Clone)]
    pub(crate) struct MdnsSdBackend {
        inner: Arc<PortableInner>,
    }

    impl MdnsSdBackend {
        pub(crate) fn new(iface: &str, btype: BonjourType) -> io::Result<Self> {
            let snapshot = InterfaceSnapshot::resolve(iface, btype)?;
            let (event_tx, _) = broadcast::channel(128);
            let inner = Arc::new(PortableInner {
                selector: iface.to_string(),
                btype,
                snapshot: Mutex::new(snapshot),
                disabled: AtomicBool::new(false),
                daemon: Mutex::new(None),
                registrations: Mutex::new(HashMap::new()),
                observed: Mutex::new(HashMap::new()),
                browsers: Mutex::new(HashSet::new()),
                event_tx,
            });

            // The task retains only a Weak reference and exits with the backend.
            let weak = Arc::downgrade(&inner);
            tokio::spawn(reconcile_loop(weak, iface.to_string(), tokio::time::interval(RECONCILE_INTERVAL)));
            Ok(Self { inner })
        }

        fn daemon(&self) -> io::Result<ServiceDaemon> {
            self.ensure_enabled()?;
            let mut guard = self.inner.daemon.lock().unwrap();
            if let Some(daemon) = guard.as_ref() {
                return Ok(daemon.clone());
            }
            let name = self.inner.snapshot.lock().unwrap().name.clone();
            // mdns-sd 0.22 enables all interfaces by default. Disable All first,
            // then enable the exact adapter; selections are applied in command
            // order before any later browse/register command.
            let daemon = ServiceDaemon::new().map_err(mdns_io)?;
            daemon.disable_interface(IfKind::All).map_err(mdns_io)?;
            daemon
                .enable_interface(IfKind::Name(name.clone()))
                .map_err(mdns_io)?;
            *guard = Some(daemon.clone());
            Ok(daemon)
        }

        fn ensure_enabled(&self) -> io::Result<()> {
            if self.inner.disabled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "mdns-sd backend was disabled after an adapter identity change",
                ));
            }
            Ok(())
        }

        fn service_info(&self, meta: &BonjourMeta) -> io::Result<ServiceInfo> {
            self.inner.service_info(meta)
        }

        fn remove_observed(&self, fullname: &str, service_type: &str) {
            self.inner.remove_observed(fullname, service_type);
        }
    }

    async fn reconcile_loop(weak: Weak<PortableInner>, selector: String, mut tick: tokio::time::Interval) {
        loop {
            tick.tick().await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.disabled.load(Ordering::Acquire) {
                return;
            }
            if let Err(err) = inner.reconcile_once() {
                warn!("mdns-sd reconcile failed closed on {selector}: {err}");
                inner.disable();
                // A disabled backend never resumes. Do not spin on a persistent
                // adapter mismatch or repeatedly touch DNS-SD after fail-closed.
                return;
            }
        }
    }

    impl PortableInner {
        fn service_info(&self, meta: &BonjourMeta) -> io::Result<ServiceInfo> {
            validate_registration_meta(meta)?;
            let snapshot = self.snapshot.lock().unwrap().clone();
            if meta.iface != snapshot.name && meta.iface != snapshot.selector {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "registration interface does not match pinned adapter",
                ));
            }
            let ips = snapshot.registration_addrs(&meta.ips, self.btype)?;
            let mut service = ServiceInfo::new(
                &meta.service_type,
                &meta.instance_name,
                &meta.hostname,
                ips.as_slice(),
                meta.port,
                meta.txt.clone(),
            )
            .map_err(mdns_io)?;
            service.set_interfaces(vec![IfKind::Name(snapshot.name)]);
            Ok(service)
        }

        fn remove_observed(&self, fullname: &str, service_type: &str) {
            self.observed.lock().unwrap().remove(fullname);
            let _ = self.event_tx.send(BackendEvent::Removed {
                service_type: service_type.to_string(),
                fullname: fullname.to_string(),
            });
        }

        fn reconcile_once(&self) -> io::Result<()> {
            let next = InterfaceSnapshot::resolve(&self.selector, self.btype)?;
            let previous = self.snapshot.lock().unwrap().clone();
            if !previous.same_adapter(&next) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "adapter identity or per-family index changed",
                ));
            }
            *self.snapshot.lock().unwrap() = next.clone();
            self.expire_observed();
            if previous.v4_addrs == next.v4_addrs && previous.v6_addrs == next.v6_addrs {
                return Ok(());
            }

            let daemon = self.daemon.lock().unwrap().clone();
            let mut updates = Vec::new();
            let mut stale = Vec::new();
            {
                let mut registrations = self.registrations.lock().unwrap();
                for (fullname, registration) in registrations.iter_mut() {
                    let mut meta = registration.meta.clone();
                    if registration.auto_ips {
                        meta.ips = next.registration_addrs(&[], self.btype)?;
                    } else {
                        let current = next.registration_addrs(&meta.ips, self.btype)?;
                        if current != meta.ips {
                            stale.push((fullname.clone(), meta.service_type.clone(), registration.token.clone()));
                            continue;
                        }
                    }
                    meta.addrs = meta
                        .ips
                        .iter()
                        .map(|ip| next.scoped_addr(*ip, meta.port))
                        .collect();
                    let service = self.service_info(&meta)?;
                    if let Some(daemon) = daemon.as_ref() {
                        daemon.unregister(fullname).map_err(mdns_io)?;
                        daemon.register(service).map_err(mdns_io)?;
                    }
                    registration.meta = meta.clone();
                    updates.push(meta);
                }
            }
            for (fullname, service_type, token) in stale {
                if let Some(registration) = self.registrations.lock().unwrap().remove(&fullname)
                    && Arc::ptr_eq(&registration.token, &token)
                {
                    mark_status(&registration.token, RegistrationStatus::Failed);
                }
                self.remove_observed(&fullname, &service_type);
            }
            for meta in updates {
                let _ = self.event_tx.send(BackendEvent::Resolved(meta));
            }

            Ok(())
        }

        fn expire_observed(&self) {
            let now = Instant::now();
            let expired = self
                .observed
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(name, observed)| (observed.expires_at <= now).then(|| (name.clone(), observed.meta.service_type.clone())))
                .collect::<Vec<_>>();
            for (fullname, service_type) in expired {
                self.remove_observed(&fullname, &service_type);
            }
        }

        fn disable(&self) {
            if self.disabled.swap(true, Ordering::AcqRel) {
                return;
            }
            let registrations = std::mem::take(&mut *self.registrations.lock().unwrap());
            if let Some(daemon) = self.daemon.lock().unwrap().as_ref() {
                for fullname in registrations.keys() {
                    let _ = daemon.unregister(fullname);
                }
            }
            let observed = std::mem::take(&mut *self.observed.lock().unwrap());
            for observed in observed.into_values() {
                let _ = self.event_tx.send(BackendEvent::Removed {
                    service_type: observed.meta.service_type,
                    fullname: observed.meta.fullname,
                });
            }
            for registration in registrations.into_values() {
                mark_status(&registration.token, RegistrationStatus::Closed);
                let _ = self.event_tx.send(BackendEvent::Removed {
                    service_type: registration.meta.service_type,
                    fullname: registration.meta.fullname,
                });
            }
        }
    }

    impl MdnsBackend for MdnsSdBackend {
        fn register(&self, meta: &BonjourMeta) -> io::Result<RegistrationToken> {
            self.ensure_enabled()?;
            let service = self.service_info(meta)?;
            let daemon = self.daemon()?;
            let token = Arc::new(std::sync::atomic::AtomicU8::new(RegistrationStatus::Pending as u8));
            let registration = TrackedRegistration::new(meta.clone(), token.clone());

            let old = self
                .inner
                .registrations
                .lock()
                .unwrap()
                .insert(meta.fullname.clone(), registration);
            if let Some(old) = old {
                mark_status(&old.token, RegistrationStatus::Closed);
                let _ = daemon.unregister(&old.meta.fullname);
            }
            if let Err(err) = daemon.register(service) {
                let current = self
                    .inner
                    .registrations
                    .lock()
                    .unwrap()
                    .remove(&meta.fullname);
                if let Some(current) = current {
                    mark_status(&current.token, RegistrationStatus::Failed);
                }
                return Err(mdns_io(err));
            }
            mark_status(&token, RegistrationStatus::Active);
            info!("registered {} through mdns-sd on {}", meta.fullname, self.inner.selector);
            let _ = self
                .inner
                .event_tx
                .send(BackendEvent::Resolved(meta.clone()));
            Ok(token)
        }

        fn unregister(&self, meta: &BonjourMeta, token: &RegistrationToken) {
            let removed = self
                .inner
                .registrations
                .lock()
                .unwrap()
                .remove(&meta.fullname)
                .filter(|registration| Arc::ptr_eq(&registration.token, token));
            let Some(registration) = removed else {
                warn!("ignoring stale mdns-sd unregister for {}", meta.fullname);
                return;
            };
            mark_status(&registration.token, RegistrationStatus::Closed);
            if let Ok(daemon) = self.daemon() {
                let _ = daemon.unregister(&meta.fullname);
            }
            let _ = self.inner.event_tx.send(BackendEvent::Removed {
                service_type: meta.service_type.clone(),
                fullname: meta.fullname.clone(),
            });
        }

        fn reannounce(&self, fullname: &str, token: &RegistrationToken) -> ReannounceOutcome {
            let registrations = self.inner.registrations.lock().unwrap();
            if registrations
                .get(fullname)
                .is_some_and(|registration| Arc::ptr_eq(&registration.token, token) && !is_terminal(&registration.token))
            {
                // mdns-sd owns announcement refresh and TTL. Do not synthesize
                // a goodbye/new-registration cycle for this hook.
                debug!("mdns-sd registration {fullname} is active; daemon refresh remains scheduled");
                ReannounceOutcome::Unsupported
            } else {
                warn!("ignoring stale mdns-sd reannounce for {fullname}");
                ReannounceOutcome::NotActive
            }
        }

        fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
            self.inner.event_tx.subscribe()
        }

        fn snapshot_service(&self, service_type: &str) -> Vec<BonjourMeta> {
            if self.inner.disabled.load(Ordering::Acquire) {
                return Vec::new();
            }
            self.inner
                .observed
                .lock()
                .unwrap()
                .values()
                .filter(|observed| observed.meta.service_type == service_type)
                .map(|observed| observed.meta.clone())
                .collect()
        }

        fn query_service(&self, service_type: &str) {
            if self.ensure_enabled().is_err() {
                return;
            }
            let service_type = service_type.to_string();
            let inserted = {
                let mut browsers = self.inner.browsers.lock().unwrap();
                browsers.insert(service_type.clone())
            };
            if !inserted {
                return;
            }
            let daemon = match self.daemon() {
                Ok(daemon) => daemon,
                Err(err) => {
                    warn!("failed to start mdns-sd browser for {service_type}: {err}");
                    self.inner.browsers.lock().unwrap().remove(&service_type);
                    return;
                }
            };
            let rx = match daemon.browse(&service_type) {
                Ok(rx) => rx,
                Err(err) => {
                    warn!("failed to browse {service_type} through mdns-sd: {err}");
                    self.inner.browsers.lock().unwrap().remove(&service_type);
                    return;
                }
            };
            let weak = Arc::downgrade(&self.inner);
            let selector = self.inner.selector.clone();
            tokio::spawn(async move {
                info!("started mdns-sd browser for {service_type} on {selector}");
                while let Ok(event) = rx.recv_async().await {
                    // Do not let the bridge task keep the daemon (and therefore
                    // its browse sender) alive in a reference cycle.
                    let Some(inner) = weak.upgrade() else { return };
                    if inner.disabled.load(Ordering::Acquire) {
                        return;
                    }
                    handle_browse_event(&inner, event);
                }
                if let Some(inner) = weak.upgrade() {
                    inner.browsers.lock().unwrap().remove(&service_type);
                }
            });
        }
    }

    /// Handle one mdns-sd browse event against the shared portable state.
    /// Extracted from the bridge task so the DNS-SD field-order contract
    /// (notably `ServiceRemoved(service_type, fullname)` in 0.22.0) is
    /// directly unit-testable.
    fn handle_browse_event(inner: &Arc<PortableInner>, event: ServiceEvent) {
        let backend = MdnsSdBackend { inner: inner.clone() };
        match event {
            ServiceEvent::ServiceResolved(service) => {
                let fullname = service.get_fullname().to_string();
                let snapshot = backend.inner.snapshot.lock().unwrap().clone();
                let result = resolved_addresses(&service, &snapshot, backend.inner.btype).and_then(|addresses| {
                    meta_from_service_parts(
                        snapshot.name.clone(),
                        &fullname,
                        service.get_hostname(),
                        service.get_port(),
                        addresses,
                        service.get_properties().clone().into_property_map_str(),
                        backend.inner.btype,
                        &snapshot,
                    )
                });
                match result {
                    Ok(meta) => {
                        backend.inner.observed.lock().unwrap().insert(
                            fullname,
                            PortableObserved {
                                meta: meta.clone(),
                                expires_at: Instant::now() + OBSERVED_TTL,
                            },
                        );
                        let _ = backend.inner.event_tx.send(BackendEvent::Resolved(meta));
                    }
                    Err(err) => debug!("dropping out-of-scope mdns-sd result {fullname}: {err}"),
                }
            }
            // mdns-sd 0.22.0: ServiceRemoved(service_type, fullname).
            // The SECOND field is the removed instance fullname; the
            // first is only the browse service type (crate doc:
            // "A service instance (service_type, fullname) was removed").
            ServiceEvent::ServiceRemoved(_browse_type, removed_fullname) => {
                if let Ok(fullname) = fqdn(&removed_fullname)
                    && let Ok((_, service_type)) = split_fullname(&fullname)
                {
                    backend.remove_observed(&fullname, &service_type);
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::interface::AdapterRecord;
        use mdns_sd::{InterfaceId, ScopedIpV4};

        #[test]
        fn resolved_scope_ids_must_match_snapshot_name_and_family_index() {
            let snapshot = InterfaceSnapshot::from_records(
                "Ethernet",
                BonjourType::Ipv6AndIpv4,
                vec![
                    AdapterRecord {
                        name: "Ethernet".into(),
                        adapter_id: Some("adapter-a".into()),
                        index: Some(7),
                        ip: "192.0.2.10".parse().unwrap(),
                        up: true,
                    },
                    AdapterRecord {
                        name: "Ethernet".into(),
                        adapter_id: Some("adapter-a".into()),
                        index: Some(9),
                        ip: "fe80::10".parse().unwrap(),
                        up: true,
                    },
                ],
            )
            .unwrap();
            let v4 = ScopedIp::V4(ScopedIpV4::new(
                "192.0.2.20".parse().unwrap(),
                InterfaceId {
                    name: "Ethernet".into(),
                    index: 7,
                },
            ));
            let unscoped_v6 = ScopedIp::from("fe80::20".parse::<IpAddr>().unwrap());
            assert!(scoped_ip_matches_snapshot(&v4, &snapshot, 7));
            assert!(!scoped_ip_matches_snapshot(&v4, &snapshot, 9));
            assert!(!scoped_ip_matches_snapshot(&unscoped_v6, &snapshot, 9));

            let foreign_v4 = ScopedIp::V4(ScopedIpV4::new(
                "192.0.2.20".parse().unwrap(),
                InterfaceId {
                    name: "Other".into(),
                    index: 7,
                },
            ));
            assert!(!scoped_ip_matches_snapshot(&foreign_v4, &snapshot, 7));
        }

        #[tokio::test]
        async fn service_removed_binds_fullname_not_browse_type() {
            // mdns-sd 0.22.0 contract: ServiceRemoved(service_type, fullname).
            // The browse type is the FIRST field; the removed instance fullname
            // is the SECOND. Regression guard: rev/2 bound them reversed, so
            // removal events were silently dropped and stopped peers lingered
            // until OBSERVED_TTL.
            let snapshot = InterfaceSnapshot::from_records(
                "Ethernet",
                BonjourType::Ipv4,
                vec![AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(7),
                    ip: "192.0.2.10".parse().unwrap(),
                    up: true,
                }],
            )
            .unwrap();
            let (event_tx, mut event_rx) = broadcast::channel(8);
            let meta = BonjourMeta {
                iface: "Ethernet".into(),
                hostname: "headunit.local.".into(),
                port: 5000,
                ips: vec!["192.0.2.10".parse().unwrap()],
                addrs: vec![],
                txt: HashMap::new(),
                service_type: "_carplay-ctrl._tcp.local.".into(),
                instance_name: "Dawn HU".into(),
                fullname: "Dawn HU._carplay-ctrl._tcp.local.".into(),
            };
            let inner = Arc::new(PortableInner {
                selector: "Ethernet".into(),
                btype: BonjourType::Ipv4,
                snapshot: Mutex::new(snapshot),
                disabled: AtomicBool::new(false),
                daemon: Mutex::new(None),
                registrations: Mutex::new(HashMap::new()),
                observed: Mutex::new({
                    let mut map = HashMap::new();
                    map.insert(
                        "Dawn HU._carplay-ctrl._tcp.local.".to_string(),
                        PortableObserved {
                            meta,
                            expires_at: Instant::now() + OBSERVED_TTL,
                        },
                    );
                    map
                }),
                browsers: Mutex::new(HashSet::new()),
                event_tx,
            });
            handle_browse_event(
                &inner,
                mdns_sd::ServiceEvent::ServiceRemoved("_carplay-ctrl._tcp.local.".into(), "Dawn HU._carplay-ctrl._tcp.local.".into()),
            );
            assert!(
                inner.observed.lock().unwrap().is_empty(),
                "ServiceRemoved must evict the observed instance"
            );
            match event_rx.try_recv() {
                Ok(BackendEvent::Removed { service_type, fullname }) => {
                    assert_eq!(fullname, "Dawn HU._carplay-ctrl._tcp.local.");
                    assert_eq!(service_type, "_carplay-ctrl._tcp.local.");
                }
                other => panic!("expected BackendEvent::Removed, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn reconcile_failure_disables_and_stops_loop() {
            let snapshot = InterfaceSnapshot::from_records(
                "Ethernet",
                BonjourType::Ipv4,
                vec![AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(7),
                    ip: "192.0.2.10".parse().unwrap(),
                    up: true,
                }],
            )
            .unwrap();
            let (event_tx, _) = broadcast::channel(8);
            let inner = Arc::new(PortableInner {
                selector: "catplay-definitely-missing-380".into(),
                btype: BonjourType::Ipv4,
                snapshot: Mutex::new(snapshot),
                disabled: AtomicBool::new(false),
                daemon: Mutex::new(None),
                registrations: Mutex::new(HashMap::new()),
                observed: Mutex::new(HashMap::new()),
                browsers: Mutex::new(HashSet::new()),
                event_tx,
            });
            let weak = Arc::downgrade(&inner);
            let task = tokio::spawn(reconcile_loop(
                weak,
                inner.selector.clone(),
                tokio::time::interval(Duration::from_millis(1)),
            ));
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("reconcile loop must stop after failing closed")
                .unwrap();
            assert!(inner.disabled.load(Ordering::Acquire));
        }
    }
}

#[cfg(feature = "mdns-sd")]
pub(crate) use imp::MdnsSdBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::AdapterRecord;

    fn snapshot() -> InterfaceSnapshot {
        InterfaceSnapshot::from_records(
            "Ethernet",
            BonjourType::Ipv6AndIpv4,
            vec![
                AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(7),
                    ip: "192.0.2.10".parse().unwrap(),
                    up: true,
                },
                AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(9),
                    ip: "fe80::10".parse().unwrap(),
                    up: true,
                },
            ],
        )
        .unwrap()
    }

    #[test]
    fn parses_dns_sd_fullname_deterministically() {
        assert_eq!(
            split_fullname("Synthetic.Car._carplay-ctrl._tcp.local.").unwrap(),
            ("Synthetic.Car".into(), "_carplay-ctrl._tcp.local.".into())
        );
        for invalid in ["", "carplay.local.", "_carplay-ctrl._tcp.local.", "Car._carplay-ctrl._tcp.example."] {
            assert!(split_fullname(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn maps_dual_stack_metadata_and_scopes_link_local_ipv6() {
        let meta = meta_from_service_parts(
            "Ethernet".into(),
            "Synthetic._test._tcp.local",
            "synthetic.local",
            7000,
            [
                "fe80::10".parse().unwrap(),
                "192.0.2.20".parse().unwrap(),
                "192.0.2.20".parse().unwrap(),
            ],
            HashMap::from([("id".into(), "offline".into())]),
            BonjourType::Ipv6AndIpv4,
            &snapshot(),
        )
        .unwrap();
        assert_eq!(meta.fullname, "Synthetic._test._tcp.local.");
        assert_eq!(meta.hostname, "synthetic.local.");
        assert_eq!(
            meta.ips,
            vec!["192.0.2.20".parse::<IpAddr>().unwrap(), "fe80::10".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(meta.addrs[1].to_string(), "[fe80::10%9]:7000");
        assert_eq!(meta.txt.get("id").map(String::as_str), Some("offline"));
    }

    #[test]
    fn drops_wrong_family_empty_and_zero_port_results() {
        assert!(
            meta_from_service_parts(
                "Ethernet".into(),
                "Synthetic._test._tcp.local.",
                "synthetic.local.",
                7000,
                ["fe80::10".parse::<IpAddr>().unwrap()],
                HashMap::new(),
                BonjourType::Ipv4,
                &snapshot(),
            )
            .is_err()
        );
        assert!(
            meta_from_service_parts(
                "Ethernet".into(),
                "Synthetic._test._tcp.local.",
                "synthetic.local.",
                0,
                ["192.0.2.20".parse::<IpAddr>().unwrap()],
                HashMap::new(),
                BonjourType::Ipv4,
                &snapshot(),
            )
            .is_err()
        );
    }

    #[test]
    fn validates_registration_names() {
        let mut meta = BonjourMeta {
            iface: "Ethernet".into(),
            hostname: "synthetic.local".into(),
            port: 7000,
            ips: vec!["192.0.2.10".parse().unwrap()],
            addrs: vec!["192.0.2.10:7000".parse().unwrap()],
            txt: HashMap::new(),
            service_type: "_test._tcp.local.".into(),
            instance_name: "Synthetic".into(),
            fullname: "Synthetic._test._tcp.local.".into(),
        };
        validate_registration_meta(&meta).unwrap();
        meta.fullname = "Other._test._tcp.local.".into();
        assert!(validate_registration_meta(&meta).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn synthetic_loopback_socket_round_trip_uses_pinned_adapter() {
        use socket2::Socket;
        use std::net::UdpSocket;
        use std::os::fd::{FromRawFd, OwnedFd};

        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let device = std::ffi::CString::new("lo").unwrap();
        let result = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                device.as_ptr().cast(),
                device.as_bytes_with_nul().len() as libc::socklen_t,
            )
        };
        if result != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::PermissionDenied {
                eprintln!("skipping SO_BINDTODEVICE loopback check: {err}");
                return;
            }
            panic!("SO_BINDTODEVICE failed: {err}");
        }
        let socket = Socket::from(owned);
        socket
            .bind(
                &"127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into(),
            )
            .unwrap();
        let sender: UdpSocket = socket.into();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        sender
            .send_to(b"synthetic-380", receiver.local_addr().unwrap())
            .unwrap();
        let mut buf = [0; 13];
        assert_eq!(receiver.recv(&mut buf).unwrap(), buf.len());
        assert_eq!(&buf, b"synthetic-380");
    }

    #[cfg(windows)]
    fn windows_loopback_index(ip: IpAddr) -> io::Result<u32> {
        if_addrs::get_if_addrs()?
            .into_iter()
            .find(|iface| iface.ip() == ip)
            .and_then(|iface| iface.index)
            .filter(|index| *index != 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, format!("no indexed loopback adapter for {ip}")))
    }

    #[cfg(windows)]
    fn windows_scoped_loopback_round_trip(bind: &str, peer: &str, level: i32, option: i32, index: u32) {
        use std::net::UdpSocket;
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{WSAGetLastError, setsockopt};

        let sender = UdpSocket::bind(bind).unwrap();
        let result = unsafe {
            setsockopt(
                sender.as_raw_socket() as usize,
                level,
                option,
                (&index as *const u32).cast(),
                std::mem::size_of::<u32>() as i32,
            )
        };
        if result != 0 {
            panic!(
                "interface-scoped setsockopt failed: {}",
                io::Error::from_raw_os_error(unsafe { WSAGetLastError() } as i32)
            );
        }
        let receiver = UdpSocket::bind(peer).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        sender
            .send_to(b"synthetic-380", receiver.local_addr().unwrap())
            .unwrap();
        let mut buf = [0; 13];
        assert_eq!(receiver.recv(&mut buf).unwrap(), buf.len());
        assert_eq!(&buf, b"synthetic-380");
    }

    #[cfg(windows)]
    #[test]
    fn synthetic_ipv4_loopback_socket_uses_iflist_index() {
        use windows_sys::Win32::Networking::WinSock::{IP_UNICAST_IF, IPPROTO_IP};

        let index = match windows_loopback_index("127.0.0.1".parse().unwrap()) {
            Ok(index) => index,
            Err(err) => {
                eprintln!("skipping Windows IPv4 loopback scope check: {err}");
                return;
            }
        };
        windows_scoped_loopback_round_trip("127.0.0.1:0", "127.0.0.1:0", IPPROTO_IP, IP_UNICAST_IF, index);
    }

    #[cfg(windows)]
    #[test]
    fn synthetic_ipv6_loopback_socket_uses_iflist_index() {
        use windows_sys::Win32::Networking::WinSock::{IPPROTO_IPV6, IPV6_UNICAST_IF};

        let index = match windows_loopback_index("::1".parse().unwrap()) {
            Ok(index) => index,
            Err(err) => {
                eprintln!("skipping Windows IPv6 loopback scope check: {err}");
                return;
            }
        };
        windows_scoped_loopback_round_trip("[::1]:0", "[::1]:0", IPPROTO_IPV6, IPV6_UNICAST_IF, index);
    }
}
