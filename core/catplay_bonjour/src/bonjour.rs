use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    ops::{Deref, DerefMut},
    sync::Arc,
    time::Duration,
};

use log::{debug, info, warn};
use tokio::{sync::watch, time::interval};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    BackendEvent, BackendSelector, BonjourCached, BonjourEntryType, BonjourError, BonjourHandler, BonjourHandlerWatch, BonjourMeta,
    MdnsBackend, entry_handle::BonjourEntryHandle,
};

#[cfg(target_os = "linux")]
use crate::{ReannounceOutcome, backend::RegistrationToken};

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub enum BonjourType {
    Ipv6,
    Ipv4,
    Ipv6AndIpv4,
}

#[derive(Clone)]
pub struct Bonjour {
    backend: Arc<dyn MdnsBackend>,
    iface: String,
}

impl Bonjour {
    /// Use the configured interface backend, preserving the historical Linux
    /// raw transport and portable non-Linux default when no override is set.
    pub fn with_iface(iface: &str, btype: BonjourType) -> Result<Self, BonjourError> {
        let selector = crate::configured_iface_backend()?;
        Self::with_backend(iface, btype, selector)
    }

    pub fn with_backend(iface: &str, btype: BonjourType, selector: BackendSelector) -> Result<Self, BonjourError> {
        if iface.is_empty() || iface == "0" {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a non-wildcard interface is required").into());
        }
        let backend: Arc<dyn MdnsBackend> = match selector {
            BackendSelector::MdnsSd => {
                #[cfg(feature = "mdns-sd")]
                {
                    Arc::new(crate::portable::MdnsSdBackend::new(iface, btype)?)
                }
                #[cfg(not(feature = "mdns-sd"))]
                {
                    let _ = (iface, btype);
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "mdns-sd backend requires the default mdns-sd feature").into());
                }
            }
            BackendSelector::Native => {
                #[cfg(target_os = "windows")]
                {
                    Arc::new(crate::native::NativeBackend::new(iface, btype)?)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = (iface, btype);
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "native DNS-SD backend requires Windows").into());
                }
            }
            BackendSelector::Raw => {
                #[cfg(target_os = "linux")]
                {
                    if let Err((family, source)) = crate::raw::MdnsAnnouncer::probe_multicast_stability(iface, btype) {
                        return Err(BonjourError::MulticastUnstable {
                            iface: iface.to_string(),
                            family,
                            source,
                        });
                    }
                    Arc::new(RawBackendAdapter::new(crate::raw::RawMdnsBackend::new(iface, btype)?))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (iface, btype);
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "raw SO_BINDTODEVICE/netlink backend requires Linux").into());
                }
            }
        };
        Ok(Self {
            backend,
            iface: iface.to_string(),
        })
    }

    pub fn register<E: BonjourEntryType>(
        &self,
        entry: E::Entry,
        hostname: &str,
        instance_name: &str,
        port: u16,
        ips: &[IpAddr],
    ) -> io::Result<BonjourEntryHandle> {
        let mut txt = HashMap::new();
        E::to_props(entry, &mut txt);
        let addrs = ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect();

        let meta = BonjourMeta {
            iface: self.iface.clone(),
            hostname: hostname.into(),
            port,
            ips: ips.into(),
            addrs,
            txt,
            service_type: E::SERVICE_TYPE.into(),
            instance_name: instance_name.into(),
            fullname: format!("{instance_name}.{}", E::SERVICE_TYPE),
        };

        debug!("Registering Bonjour [{}] meta: {:?}", meta.service_type, meta);
        let reg_token = self.backend.register(&meta)?;
        info!("Starting advertisement of Bonjour '{}' at {}", meta.instance_name, E::SERVICE_TYPE);

        let fullname = meta.fullname.clone();
        let reannounce_backend = self.backend.clone();
        let reannounce_token = reg_token.clone();
        let reannounce_fn = Arc::new(move || reannounce_backend.reannounce(&fullname, &reannounce_token));

        let close_backend = self.backend.clone();
        let close_meta = meta.clone();
        let close_token = reg_token.clone();
        let close_fn = Arc::new(move || close_backend.unregister(&close_meta, &close_token));
        Ok(BonjourEntryHandle::new(meta, reg_token, reannounce_fn, close_fn))
    }

    pub fn watch<E: BonjourEntryType>(&self) -> BonjourLiveCache<E> {
        let (handler, rx) = BonjourHandlerWatch::<E>::new();
        let handler = Arc::new(handler);
        let backend = self.backend.clone();
        let mut events = backend.subscribe();

        let task = tokio::spawn(async move {
            info!("Starting Bonjour observer for {}", handler.service_type());
            handler.clear_cache();
            for meta in backend.snapshot_service(handler.service_type()) {
                let _ = handler.on_resolved(meta);
            }
            backend.query_service(handler.service_type());
            let mut query_tick = interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = query_tick.tick() => {
                        backend.query_service(handler.service_type());
                    }
                    event = events.recv() => {
                        let ev = match event {
                            Ok(ev) => ev,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!(
                                    "Bonjour observer lagged for {} (skipped {} events), rehydrating cache",
                                    handler.service_type(),
                                    skipped
                                );
                                handler.clear_cache();
                                for meta in backend.snapshot_service(handler.service_type()) {
                                    let _ = handler.on_resolved(meta);
                                }
                                backend.query_service(handler.service_type());
                                continue;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        };
                        let mut dirty = false;
                        debug!("Bonjour event: {ev:?}");
                        match ev {
                            BackendEvent::Resolved(meta) => dirty |= handler.on_resolved(meta),
                            BackendEvent::Removed { service_type, fullname } => {
                                dirty |= handler.on_removed(&service_type, &fullname)
                            }
                        }
                        if dirty {
                            debug!("Bonjour cache updated ({})", handler.service_type());
                        }
                    }
                }
            }
        });

        BonjourLiveCache {
            rx,
            service_type: E::SERVICE_TYPE.into(),
            _task: Arc::new(AbortOnDropHandle::new(task)),
        }
    }
}

#[cfg(target_os = "linux")]
struct RawBackendAdapter {
    raw: Arc<crate::raw::RawMdnsBackend>,
    event_tx: tokio::sync::broadcast::Sender<BackendEvent>,
    _bridge: AbortOnDropHandle<()>,
}

#[cfg(target_os = "linux")]
impl RawBackendAdapter {
    fn new(raw: crate::raw::RawMdnsBackend) -> Self {
        let raw = Arc::new(raw);
        let (event_tx, _) = tokio::sync::broadcast::channel(128);
        let mut events = raw.subscribe();
        let tx = event_tx.clone();
        let bridge = tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    // A lagged bridge must keep forwarding later events; the
                    // watch task rehydrates its cache from the backend snapshot.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!("raw Bonjour backend bridge lagged by {skipped} events");
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let event = match event {
                    crate::raw::RawMdnsEvent::Resolved(meta) => BackendEvent::Resolved(meta),
                    crate::raw::RawMdnsEvent::Removed { service_type, fullname } => BackendEvent::Removed { service_type, fullname },
                };
                // No current receiver is expected (the adapter outlives each
                // watch); broadcast already drops the event, so keep bridging.
                let _ = tx.send(event);
            }
        });
        Self {
            raw,
            event_tx,
            _bridge: AbortOnDropHandle::new(bridge),
        }
    }
}

#[cfg(target_os = "linux")]
impl MdnsBackend for RawBackendAdapter {
    fn register(&self, meta: &BonjourMeta) -> io::Result<RegistrationToken> {
        self.raw.register(meta)
    }

    fn unregister(&self, meta: &BonjourMeta, token: &RegistrationToken) {
        self.raw.unregister(meta, token);
    }

    fn reannounce(&self, fullname: &str, token: &RegistrationToken) -> ReannounceOutcome {
        self.raw.reannounce(fullname, token)
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<BackendEvent> {
        self.event_tx.subscribe()
    }

    fn snapshot_service(&self, service_type: &str) -> Vec<BonjourMeta> {
        self.raw.snapshot_service(service_type)
    }

    fn query_service(&self, service_type: &str) {
        self.raw.query_service(service_type);
    }
}

pub struct BonjourLiveCache<E: BonjourEntryType> {
    service_type: String,
    rx: watch::Receiver<HashMap<String, BonjourCached<E::Entry>>>,
    _task: Arc<AbortOnDropHandle<()>>,
}

impl<E: BonjourEntryType> Clone for BonjourLiveCache<E> {
    fn clone(&self) -> Self {
        Self {
            service_type: self.service_type.clone(),
            rx: self.rx.clone(),
            _task: self._task.clone(),
        }
    }
}

impl<E: BonjourEntryType> Deref for BonjourLiveCache<E> {
    type Target = watch::Receiver<HashMap<String, BonjourCached<E::Entry>>>;

    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

impl<E: BonjourEntryType> DerefMut for BonjourLiveCache<E> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rx
    }
}

impl<E: BonjourEntryType> Drop for BonjourLiveCache<E> {
    fn drop(&mut self) {
        info!("Stopping Bonjour observer for {}", self.service_type)
    }
}

impl Drop for Bonjour {
    fn drop(&mut self) {
        debug!("Bonjour was dropped!");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use catplay_tracing::logger::setup_test_logger;
    use tokio::time::sleep;

    use crate::{
        BackendEvent, Bonjour, BonjourCached, BonjourEntryType, BonjourMeta, ReannounceOutcome, RegistrationStatus,
        backend::{MdnsBackend, RegistrationToken, mark_status},
        bonjour::BonjourType,
        get_bonjour_txt_optional,
    };

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CarPlayCtrlBonjourEntry {
        pub srcvers: String,
        pub id: String,
    }

    impl BonjourEntryType for CarPlayCtrlBonjourEntry {
        const SERVICE_TYPE: &'static str = "_carplay-ctrl._tcp.local.";
        type Entry = CarPlayCtrlBonjourEntry;

        fn from_props(data: &HashMap<String, String>) -> CarPlayCtrlBonjourEntry {
            Self {
                srcvers: get_bonjour_txt_optional(data, "srcvers"),
                id: get_bonjour_txt_optional(data, "id"),
            }
        }

        fn to_props(data: CarPlayCtrlBonjourEntry, output: &mut HashMap<String, String>) {
            output.insert("srcvers".into(), data.srcvers.clone());
            output.insert("id".into(), data.id.clone());
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn native_backend_fails_closed_off_windows() {
        let error = Bonjour::with_backend("lo", BonjourType::Ipv4, crate::BackendSelector::Native)
            .err()
            .unwrap();
        assert_eq!(io::Error::from(error).kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn raw_backend_fails_closed_off_linux() {
        let error = Bonjour::with_backend("lo", BonjourType::Ipv4, crate::BackendSelector::Raw)
            .err()
            .unwrap();
        assert_eq!(io::Error::from(error).kind(), io::ErrorKind::Unsupported);
    }

    #[derive(Clone)]
    struct FakeBackend {
        token: RegistrationToken,
        reannounce_outcome: ReannounceOutcome,
        reannounced: Arc<std::sync::atomic::AtomicUsize>,
        unregistered: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeBackend {
        fn new(status: RegistrationStatus, reannounce_outcome: ReannounceOutcome) -> Self {
            let token = crate::backend::registration_token(status);
            Self {
                token,
                reannounce_outcome,
                reannounced: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                unregistered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    impl MdnsBackend for FakeBackend {
        fn register(&self, _meta: &BonjourMeta) -> io::Result<RegistrationToken> {
            Ok(self.token.clone())
        }
        fn unregister(&self, _meta: &BonjourMeta, _token: &RegistrationToken) {
            self.unregistered.fetch_add(1, Ordering::Relaxed);
            mark_status(&self.token, RegistrationStatus::Closed);
        }
        fn reannounce(&self, _fullname: &str, token: &RegistrationToken) -> ReannounceOutcome {
            if crate::backend::is_terminal(token) {
                return ReannounceOutcome::NotActive;
            }
            self.reannounced.fetch_add(1, Ordering::Relaxed);
            self.reannounce_outcome
        }
        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<BackendEvent> {
            let (tx, rx) = tokio::sync::broadcast::channel(1);
            drop(tx);
            rx
        }
        fn snapshot_service(&self, _service_type: &str) -> Vec<BonjourMeta> {
            Vec::new()
        }
        fn query_service(&self, _service_type: &str) {}
    }

    #[test]
    fn registration_handle_exposes_async_failure_and_reannounce_semantics() {
        let backend = Arc::new(FakeBackend::new(RegistrationStatus::Pending, ReannounceOutcome::Unsupported));
        let bonjour = Bonjour {
            backend: backend.clone(),
            iface: "lo".into(),
        };
        let handle = bonjour
            .register::<CarPlayCtrlBonjourEntry>(
                CarPlayCtrlBonjourEntry {
                    srcvers: "1".into(),
                    id: "id".into(),
                },
                "host.local.",
                "carplay",
                7000,
                &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            )
            .unwrap();
        assert_eq!(handle.registration_status(), RegistrationStatus::Pending);
        assert_eq!(handle.reannounce(), ReannounceOutcome::Unsupported);
        assert_eq!(backend.reannounced.load(Ordering::Relaxed), 1);

        // Simulate async backend failure after start.
        mark_status(&backend.token, RegistrationStatus::Failed);
        assert_eq!(handle.registration_status(), RegistrationStatus::Failed);
        assert!(!handle.is_healthy());
        // Backend reports not-active once terminal failure is observed.
        assert_eq!(handle.reannounce(), ReannounceOutcome::NotActive);
        mark_status(&backend.token, RegistrationStatus::Closed);
        assert_eq!(handle.reannounce(), ReannounceOutcome::NotActive);
    }

    #[test]
    fn registration_handle_reports_actual_reannounce() {
        let backend = Arc::new(FakeBackend::new(RegistrationStatus::Active, ReannounceOutcome::Reannounced));
        let bonjour = Bonjour {
            backend: backend.clone(),
            iface: "lo".into(),
        };
        let handle = bonjour
            .register::<CarPlayCtrlBonjourEntry>(
                CarPlayCtrlBonjourEntry {
                    srcvers: "1".into(),
                    id: "id".into(),
                },
                "host.local.",
                "carplay",
                7000,
                &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            )
            .unwrap();
        assert_eq!(handle.reannounce(), ReannounceOutcome::Reannounced);
        assert_eq!(backend.reannounced.load(Ordering::Relaxed), 1);
    }
    #[cfg(feature = "mdns-sd")]
    #[test]
    fn portable_backend_rejects_missing_adapter_without_fallback() {
        let error = Bonjour::with_backend("catplay-380-definitely-missing", BonjourType::Ipv4, crate::BackendSelector::MdnsSd)
            .err()
            .unwrap();
        assert_eq!(io::Error::from(error).kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn test_wifi_register() {
        setup_test_logger(false);

        let bonjour = Bonjour::with_iface("wlan0", BonjourType::Ipv4).unwrap();
        let entry = CarPlayCtrlBonjourEntry {
            srcvers: "123".into(),
            id: "321".into(),
        };
        let _handle = bonjour
            .register::<CarPlayCtrlBonjourEntry>(entry, "carplay2.local.", "carplay2", 7000, &[])
            .unwrap();
        let _watcher = bonjour.watch::<CarPlayCtrlBonjourEntry>();

        sleep(Duration::from_secs(30)).await;
    }

    #[tokio::test]
    async fn test_register_unregister_autoip() {
        setup_test_logger(false);

        let bonjour = Bonjour::with_iface("lo", BonjourType::Ipv6AndIpv4).unwrap();
        let entry = CarPlayCtrlBonjourEntry {
            srcvers: "123".into(),
            id: "321".into(),
        };
        let ips = vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))];

        let handle = bonjour
            .register::<CarPlayCtrlBonjourEntry>(entry, "carplay.local.", "carplay", 7000, &[])
            .unwrap();
        let watcher = bonjour.watch::<CarPlayCtrlBonjourEntry>();

        sleep(Duration::from_secs(5)).await;

        let expect_meta = BonjourMeta {
            iface: "lo".into(),
            hostname: "carplay.local.".into(),
            port: 7000,
            ips: ips.clone(),
            txt: HashMap::from([("id".into(), "321".into()), ("srcvers".into(), "123".into())]),
            service_type: "_carplay-ctrl._tcp.local.".into(),
            instance_name: "carplay".into(),
            addrs: ips.iter().map(|i| SocketAddr::new(*i, 7000)).collect(),
            fullname: "carplay._carplay-ctrl._tcp.local.".into(),
        };
        let expect_entry = CarPlayCtrlBonjourEntry {
            srcvers: "123".into(),
            id: "321".into(),
        };

        let mut expect_map = HashMap::new();
        expect_map.insert(
            "carplay._carplay-ctrl._tcp.local.".to_string(),
            BonjourCached::<CarPlayCtrlBonjourEntry> {
                entry: crate::BonjourEntry {
                    meta: expect_meta,
                    data: expect_entry,
                },
                last_ping: None,
                masked: false,
            },
        );

        assert_eq!(watcher.borrow().clone(), expect_map, "Registration failed");

        drop(handle);
        sleep(Duration::from_secs(3)).await;
        assert_eq!(watcher.borrow().clone(), HashMap::new(), "Unregistration failed");
    }

    /// Regression: the raw adapter bridge used to exit on the first event sent
    /// while no watch existed (or on any lag), so every later watch received
    /// nothing but its initial snapshot.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn raw_event_bridge_survives_a_send_without_receivers() {
        setup_test_logger(false);
        let adapter = super::RawBackendAdapter::new(crate::raw::RawMdnsBackend::new("lo", BonjourType::Ipv4).unwrap());
        let meta = BonjourMeta {
            iface: "lo".into(),
            hostname: "bridge-test.local.".into(),
            port: 7001,
            ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7001)],
            txt: HashMap::new(),
            service_type: "_bridge-test._tcp.local.".into(),
            instance_name: "bridge".into(),
            fullname: "bridge._bridge-test._tcp.local.".into(),
        };
        // The registration emits a Resolved event while no receiver exists.
        adapter.register(&meta).unwrap();
        sleep(Duration::from_millis(100)).await;
        // A later subscriber must still receive subsequent events.
        let mut events = adapter.subscribe();
        let token = adapter.register(&meta).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("raw event bridge stopped after a send without receivers")
            .unwrap();
        assert!(matches!(event, BackendEvent::Resolved(_)));
        adapter.unregister(&meta, &token);
    }
}
