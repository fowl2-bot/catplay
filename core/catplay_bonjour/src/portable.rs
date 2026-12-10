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
    use mdns_sd::{DaemonStatus, IfKind, ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};

    /// Upper bound for waiting on an mdns-sd daemon thread to acknowledge
    /// `Command::Exit`. The daemon wakes its poller for the exit command, so
    /// in practice the acknowledgement is immediate; this bound only stops a
    /// wedged daemon thread from hanging `disable`/drop forever.
    const DAEMON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

    fn mdns_io(error: mdns_sd::Error) -> io::Error {
        let kind = match &error {
            mdns_sd::Error::Again => io::ErrorKind::WouldBlock,
            mdns_sd::Error::DaemonShutdown => io::ErrorKind::BrokenPipe,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, error.to_string())
    }

    /// Explicitly shut down an mdns-sd daemon, bounded.
    ///
    /// mdns-sd 0.22.0 has no `Drop` for `ServiceDaemon`: its thread holds an
    /// internal clone of the command sender, so dropping every external
    /// handle never disconnects the command channel and the thread (with
    /// its IPv4/IPv6 multicast sockets) lives forever. Only
    /// `Command::Exit`, sent by [`ServiceDaemon::shutdown`], ends it. The
    /// daemon's exit cleanup unregisters registered services (goodbye
    /// packets) and stops browse/hostname operations before acknowledging.
    ///
    /// This blocks until the daemon acknowledges shutdown or the bounded
    /// timeout elapses; the acknowledgement is sent just before the daemon
    /// thread drops its sockets, so callers that must observe the sockets
    /// gone still need a short bounded poll afterwards.
    fn shutdown_daemon_bounded(daemon: &ServiceDaemon) {
        let deadline = Instant::now() + DAEMON_SHUTDOWN_TIMEOUT;
        loop {
            match daemon.shutdown() {
                Ok(rx) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(remaining) {
                        Ok(DaemonStatus::Shutdown) => {
                            debug!("mdns-sd daemon acknowledged shutdown");
                        }
                        Ok(other) => {
                            warn!("mdns-sd daemon returned unexpected shutdown status: {other:?}");
                        }
                        Err(err) => {
                            warn!(
                                "timed out after {DAEMON_SHUTDOWN_TIMEOUT:?} waiting for mdns-sd daemon shutdown; \
                                 daemon thread may linger: {err}"
                            );
                        }
                    }
                    return;
                }
                Err(mdns_sd::Error::Again) if Instant::now() < deadline => {
                    // Command queue full; the daemon drains it each poll
                    // iteration, so retry briefly within the same bound.
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(mdns_sd::Error::DaemonShutdown) => {
                    debug!("mdns-sd daemon already shut down");
                    return;
                }
                Err(err) => {
                    warn!("failed to queue mdns-sd daemon shutdown: {err}");
                    return;
                }
            }
        }
    }

    /// Create a daemon and apply `configure` to it. On configuration
    /// failure the partially-initialized daemon is explicitly shut down
    /// before the error is returned: dropping the handle alone would leak
    /// its thread and sockets (see [`shutdown_daemon_bounded`]).
    fn create_configured_daemon<F>(port: u16, configure: F) -> io::Result<ServiceDaemon>
    where
        F: FnOnce(&ServiceDaemon) -> mdns_sd::Result<()>,
    {
        let daemon = ServiceDaemon::new_with_port(port).map_err(mdns_io)?;
        if let Err(err) = configure(&daemon) {
            warn!("mdns-sd daemon configuration failed on port {port}: {err}; shutting down partially-initialized daemon");
            shutdown_daemon_bounded(&daemon);
            return Err(mdns_io(err));
        }
        Ok(daemon)
    }

    fn disabled_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "mdns-sd backend was disabled after an adapter identity change",
        )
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
                // Re-check under the lock: `disable` flips the flag before
                // taking the daemon out, and must not let a caller that was
                // waiting on this lock resurrect or use a shut-down daemon.
                self.ensure_enabled()?;
                return Ok(daemon.clone());
            }
            self.ensure_enabled()?;
            let name = self.inner.snapshot.lock().unwrap().name.clone();
            // mdns-sd 0.22 enables all interfaces by default. Disable All first,
            // then enable the exact adapter; selections are applied in command
            // order before any later browse/register command. Configuration
            // failure shuts the partially-initialized daemon down inside
            // `create_configured_daemon` instead of leaking its sockets.
            let daemon = create_configured_daemon(mdns_sd::MDNS_PORT, |daemon| {
                daemon.disable_interface(IfKind::All)?;
                daemon.enable_interface(IfKind::Name(name))
            })?;
            if self.inner.disabled.load(Ordering::Acquire) {
                // `disable` ran while this daemon was being created. It is
                // blocked on the lock above to take the daemon, so nothing
                // was stored yet: do not store or hand out a daemon for a
                // fail-closed backend.
                drop(guard);
                shutdown_daemon_bounded(&daemon);
                return Err(disabled_error());
            }
            *guard = Some(daemon.clone());
            Ok(daemon)
        }

        fn ensure_enabled(&self) -> io::Result<()> {
            if self.inner.disabled.load(Ordering::Acquire) {
                return Err(disabled_error());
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
        /// Take the owned daemon out of its slot (leaving `None`), recovering
        /// a poisoned lock so teardown still happens on poisoned paths.
        fn take_daemon(&self) -> Option<ServiceDaemon> {
            let mut guard = match self.daemon.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        }

        /// Clone the owned daemon handle if one already exists. Never
        /// creates a daemon: callers such as `unregister` must not bind
        /// multicast sockets for an operation on a daemon that was never
        /// started (or has already been shut down).
        fn existing_daemon(&self) -> Option<ServiceDaemon> {
            match self.daemon.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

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
            let browsers = std::mem::take(&mut *self.browsers.lock().unwrap());
            // Take the daemon out of its slot first so no concurrent caller
            // can resurrect or reuse it (callers re-check `disabled` under
            // the daemon lock), then fail closed on it: graceful unregister
            // and browse-stop are queued before the bounded shutdown, whose
            // own cleanup sends goodbye packets for anything still
            // registered in the daemon. Previously `disable` only
            // unregistered, leaving the daemon thread and its IPv4/IPv6
            // sockets alive for the life of the process.
            let daemon = self.take_daemon();
            if let Some(daemon) = daemon.as_ref() {
                for fullname in registrations.keys() {
                    if let Err(err) = daemon.unregister(fullname) {
                        debug!("mdns-sd unregister of {fullname} during disable failed: {err}");
                    }
                }
                for service_type in &browsers {
                    if let Err(err) = daemon.stop_browse(service_type) {
                        debug!("mdns-sd stop_browse of {service_type} during disable failed: {err}");
                    }
                }
            }
            if let Some(daemon) = daemon {
                shutdown_daemon_bounded(&daemon);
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

    /// Last-owner shutdown. `PortableInner` is held behind `Arc` by every
    /// backend owner (the `Bonjour` clone, live-cache watch task and entry
    /// handles), so this runs only when the final owner is gone and cannot
    /// disturb a daemon still shared through `with_bonjour`. Browse-bridge
    /// and reconcile tasks hold only `Weak` references.
    ///
    /// Without this, dropping the stored `ServiceDaemon` handle changed
    /// nothing: mdns-sd has no `Drop` and its thread holds an internal
    /// command sender, so each reconnect accumulated another daemon thread
    /// with its IPv4/IPv6 `:5353` sockets. The shutdown's own cleanup
    /// unregisters any still-registered services with goodbye packets.
    impl Drop for PortableInner {
        fn drop(&mut self) {
            self.disabled.store(true, Ordering::Release);
            // `&mut self` here means no other strong owner can be holding
            // the mutexes; still recover from poisoning so a panicked
            // former holder cannot skip daemon shutdown.
            let daemon = match self.daemon.get_mut() {
                Ok(guard) => guard.take(),
                Err(poisoned) => poisoned.into_inner().take(),
            };
            if let Some(daemon) = daemon {
                shutdown_daemon_bounded(&daemon);
            }
        }
    }

    impl MdnsBackend for MdnsSdBackend {
        fn register(&self, meta: &BonjourMeta) -> io::Result<RegistrationToken> {
            self.ensure_enabled()?;
            let service = self.service_info(meta)?;
            let daemon = self.daemon()?;
            let token = crate::backend::registration_token(RegistrationStatus::Pending);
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
            // Use only an already-running daemon. Creating one here (the
            // previous `self.daemon()` call) bound :5353 sockets for a
            // no-op unregister on a never-started or already shut-down
            // backend and leaked them. If no daemon exists, the
            // registration never reached mdns-sd, so nothing is owed.
            if let Some(daemon) = self.inner.existing_daemon() {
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

        // ---- Issue #716: mdns-sd daemon/socket leak across reconnects ----
        //
        // mdns-sd 0.22.0 has no `Drop` for `ServiceDaemon` and its thread
        // holds an internal command sender, so dropping handles alone leaks
        // the thread and its multicast sockets. These tests pin the explicit
        // bounded shutdown on the three lifecycle exits: partial-init
        // failure, fail-closed `disable`, and last-owner drop. Daemons here
        // use a custom/ephemeral port, never the live :5353 mDNS port.

        fn lifecycle_meta(fullname: &str, service_type: &str) -> BonjourMeta {
            BonjourMeta {
                iface: "Ethernet".into(),
                hostname: "headunit.local.".into(),
                port: 7000,
                ips: vec!["192.0.2.10".parse().unwrap()],
                addrs: vec![],
                txt: HashMap::new(),
                service_type: service_type.into(),
                instance_name: fullname.split('.').next().unwrap_or(fullname).into(),
                fullname: fullname.into(),
            }
        }

        fn lifecycle_inner(
            daemon: Option<ServiceDaemon>,
            registrations: HashMap<String, TrackedRegistration>,
            observed: HashMap<String, PortableObserved>,
            browsers: HashSet<String>,
            event_tx: broadcast::Sender<BackendEvent>,
        ) -> Arc<PortableInner> {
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
            Arc::new(PortableInner {
                selector: "Ethernet".into(),
                btype: BonjourType::Ipv4,
                snapshot: Mutex::new(snapshot),
                disabled: AtomicBool::new(false),
                daemon: Mutex::new(daemon),
                registrations: Mutex::new(registrations),
                observed: Mutex::new(observed),
                browsers: Mutex::new(browsers),
                event_tx,
            })
        }

        fn test_daemon_with_port(port: u16) -> Option<ServiceDaemon> {
            match ServiceDaemon::new_with_port(port) {
                Ok(daemon) => Some(daemon),
                Err(err) => {
                    eprintln!("skipping mdns-sd lifecycle test; cannot create daemon on port {port}: {err}");
                    None
                }
            }
        }

        /// Bounded poll until `daemon` reports `DaemonStatus::Shutdown`.
        /// While running, `status()` answers `Running(..)`; once the daemon
        /// thread has exited it answers `Shutdown` directly.
        fn wait_for_daemon_shutdown(daemon: &ServiceDaemon) {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match daemon.status() {
                    Ok(rx) => {
                        if let Ok(DaemonStatus::Shutdown) = rx.recv_timeout(Duration::from_millis(100)) {
                            return;
                        }
                    }
                    Err(mdns_sd::Error::DaemonShutdown) => return,
                    Err(_) => {}
                }
                assert!(
                    Instant::now() < deadline,
                    "mdns-sd daemon did not shut down within the bounded wait"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn partial_init_failure_shuts_down_created_daemon() {
            let captured: Arc<Mutex<Option<ServiceDaemon>>> = Arc::new(Mutex::new(None));
            let capture = captured.clone();
            let result = create_configured_daemon(0, |daemon| {
                *capture.lock().unwrap() = Some(daemon.clone());
                Err(mdns_sd::Error::Msg("synthetic partial init failure".into()))
            });
            let err = match result {
                Ok(_) => panic!("partial-init failure must be returned as an error"),
                Err(err) => err,
            };
            let Some(daemon) = captured.lock().unwrap().clone() else {
                // Daemon creation itself failed before `configure` ran
                // (restricted test environment); there is no thread to leak.
                eprintln!("skipping partial-init test; cannot create a test daemon: {err}");
                return;
            };
            assert_eq!(err.kind(), io::ErrorKind::Other);
            assert!(err.to_string().contains("synthetic partial init failure"), "{err}");
            // Regression: dropping the handle alone left this daemon running.
            wait_for_daemon_shutdown(&daemon);
        }

        #[test]
        fn disable_shuts_down_daemon_and_fails_closed() {
            let Some(daemon) = test_daemon_with_port(0) else { return };
            let daemon_handle = daemon.clone();
            let (event_tx, mut event_rx) = broadcast::channel(8);
            let registration_meta = lifecycle_meta("Mine._carplay-716._tcp.local.", "_carplay-716._tcp.local.");
            let token = crate::backend::registration_token(RegistrationStatus::Active);
            let mut registrations = HashMap::new();
            registrations.insert(
                registration_meta.fullname.clone(),
                TrackedRegistration::new(registration_meta.clone(), token.clone()),
            );
            let mut observed_map = HashMap::new();
            observed_map.insert(
                "Peer._carplay-716._tcp.local.".to_string(),
                PortableObserved {
                    meta: lifecycle_meta("Peer._carplay-716._tcp.local.", "_carplay-716._tcp.local."),
                    expires_at: Instant::now() + OBSERVED_TTL,
                },
            );
            let inner = lifecycle_inner(
                Some(daemon),
                registrations,
                observed_map,
                HashSet::from(["_carplay-716._tcp.local.".to_string()]),
                event_tx,
            );

            inner.disable();

            assert!(inner.disabled.load(Ordering::Acquire));
            assert!(
                inner.daemon.lock().unwrap().is_none(),
                "disable must take the daemon out of its slot, not leave it running"
            );
            assert!(inner.registrations.lock().unwrap().is_empty());
            assert!(inner.browsers.lock().unwrap().is_empty(), "disable must stop/clear browse state");
            assert!(inner.observed.lock().unwrap().is_empty());
            assert_eq!(crate::backend::status_of(&token), RegistrationStatus::Closed);
            let mut removed = Vec::new();
            while let Ok(BackendEvent::Removed { fullname, .. }) = event_rx.try_recv() {
                removed.push(fullname);
            }
            assert!(removed.contains(&"Mine._carplay-716._tcp.local.".to_string()), "removed: {removed:?}");
            assert!(removed.contains(&"Peer._carplay-716._tcp.local.".to_string()), "removed: {removed:?}");
            wait_for_daemon_shutdown(&daemon_handle);

            // Fail-closed afterwards: no operation may resurrect a daemon.
            let backend = MdnsSdBackend { inner: inner.clone() };
            let register_err = backend.register(&registration_meta).unwrap_err();
            assert_eq!(register_err.kind(), io::ErrorKind::AddrNotAvailable);
            backend.query_service("_carplay-716._tcp.local.");
            assert!(inner.daemon.lock().unwrap().is_none(), "query after disable must not recreate a daemon");
            assert!(inner.browsers.lock().unwrap().is_empty());

            // Idempotent: a second disable is a no-op, not a second shutdown.
            inner.disable();
            assert!(inner.daemon.lock().unwrap().is_none());
        }

        #[test]
        fn last_owner_drop_shuts_down_daemon_bounded() {
            let Some(daemon) = test_daemon_with_port(0) else { return };
            let daemon_handle = daemon.clone();
            let (event_tx, _) = broadcast::channel(8);
            let inner = lifecycle_inner(Some(daemon), HashMap::new(), HashMap::new(), HashSet::new(), event_tx);
            let weak = Arc::downgrade(&inner);

            drop(inner);

            assert!(weak.upgrade().is_none(), "last strong owner must be gone");
            // Regression: with no explicit shutdown this daemon stayed
            // Running (and its sockets stayed bound) forever.
            wait_for_daemon_shutdown(&daemon_handle);
        }

        /// Deterministic repeated start/drop/reconnect sessions. Each cycle
        /// starts a daemon, attaches owner state (a tracked registration and a
        /// browse entry), then ends the session either by a fail-closed
        /// `disable` followed by the last owner dropping, or by the last owner
        /// dropping alone. Every cycle must shut its daemon down within the
        /// bounded wait and leave no owner state reachable. Kernel socket
        /// tables are not read here; the native socket-count gate is separate.
        #[test]
        fn repeated_start_drop_reconnect_cycles_shut_down_each_daemon() {
            for cycle in 0..5 {
                let Some(daemon) = test_daemon_with_port(0) else { return };
                let daemon_handle = daemon.clone();
                let (event_tx, _) = broadcast::channel(16);
                let meta = lifecycle_meta(
                    &format!("Cycle{cycle}._carplay-716._tcp.local."),
                    "_carplay-716._tcp.local.",
                );
                let token = crate::backend::registration_token(RegistrationStatus::Active);
                let registrations = HashMap::from([(
                    meta.fullname.clone(),
                    TrackedRegistration::new(meta.clone(), token.clone()),
                )]);
                let inner = lifecycle_inner(
                    Some(daemon),
                    registrations,
                    HashMap::new(),
                    HashSet::from(["_carplay-716._tcp.local.".to_string()]),
                    event_tx,
                );
                let weak = Arc::downgrade(&inner);

                if cycle % 2 == 0 {
                    inner.disable();
                    assert_eq!(
                        crate::backend::status_of(&token),
                        RegistrationStatus::Closed,
                        "cycle {cycle}: disable must close the registration"
                    );
                    assert!(inner.daemon.lock().unwrap().is_none(), "cycle {cycle}: disable must release the daemon");
                }
                drop(inner);

                assert!(weak.upgrade().is_none(), "cycle {cycle}: last owner must be gone");
                wait_for_daemon_shutdown(&daemon_handle);
            }
        }

        #[cfg(target_os = "linux")]
        fn count_udp_port_sockets(port: u16) -> usize {
            let needle = format!(":{port:04X}");
            let mut total = 0;
            for path in ["/proc/net/udp", "/proc/net/udp6"] {
                let Ok(content) = std::fs::read_to_string(path) else {
                    continue;
                };
                for line in content.lines().skip(1) {
                    let mut fields = line.split_whitespace();
                    let _sl = fields.next();
                    let Some(local) = fields.next() else { continue };
                    if local.ends_with(&needle) {
                        total += 1;
                    }
                }
            }
            total
        }

        /// Native socket-count check: repeated create/drop cycles on a
        /// dedicated test port must return the kernel UDP socket count for
        /// that port to its baseline (bounded poll; the daemon thread drops
        /// its sockets just after acknowledging shutdown). Uses no live
        /// interface and never binds the production :5353 port.
        #[cfg(target_os = "linux")]
        #[test]
        #[ignore = "native socket-count gate (#716): operator-run only; reads kernel UDP tables, not claimed"]
        fn repeated_last_owner_drops_return_native_socket_count_to_baseline() {
            const PORT: u16 = 55353;
            let baseline = count_udp_port_sockets(PORT);
            for cycle in 0..3 {
                let Some(daemon) = test_daemon_with_port(PORT) else { return };
                let (event_tx, _) = broadcast::channel(8);
                let inner = lifecycle_inner(Some(daemon), HashMap::new(), HashMap::new(), HashSet::new(), event_tx);

                let deadline = Instant::now() + Duration::from_secs(1);
                while count_udp_port_sockets(PORT) <= baseline && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if count_udp_port_sockets(PORT) <= baseline {
                    eprintln!("skipping socket-count check; daemon sockets not observable on port {PORT}");
                    return;
                }

                drop(inner);

                let deadline = Instant::now() + Duration::from_secs(2);
                while count_udp_port_sockets(PORT) > baseline && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    count_udp_port_sockets(PORT) <= baseline,
                    "cycle {cycle}: mdns-sd sockets leaked after last-owner drop \
                     (baseline {baseline}, now {})",
                    count_udp_port_sockets(PORT)
                );
            }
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
