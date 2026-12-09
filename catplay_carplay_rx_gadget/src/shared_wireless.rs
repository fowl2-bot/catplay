//! Offline preparation of distinct logical receivers sharing one Bluetooth
//! registration. No live activation API until authenticated CarPlay admission
//! can enforce the explicit controller-to-peer binding.
use std::{collections::{HashMap, HashSet}, io, sync::{Arc, atomic::{AtomicBool, Ordering}}};
use super::shared_activation::{self, Backend, Step};
use catplay_carplay::carplay_rx::{
    AirPlayReceiverProfile, AirPlayReceiverSink,
    sink::{AirPlayEndpoint, AirPlayServer, AirPlayServerShared},
};
use catplay_hap::{HomekitStorageRef, PairingRevocation};
use catplay_iap2_bt::{BluetoothManager, BluetoothPeerRoute};
use catplay_mfi::MfiDeficeRef;
use catplay_util::{ArcBox, AsyncShutdown, EventSleeper, EventToken};
use catplay_bonjour::RegistrationStatus;
use tokio::sync::watch;
use macaddr::MacAddr6;
use crate::{CarPlayServerSession, CarPlaySessionIdentity};

/// Caller supplies an explicitly associated Bluetooth peer and a separately
/// enrolled HomeKit store. Preparation never creates or copies credentials.
pub struct SharedWirelessReceiverSpec<T: AirPlayReceiverSink> {
    pub peer: MacAddr6,
    pub identity: CarPlaySessionIdentity,
    pub homekit: HomekitStorageRef,
    pub mfi: Option<MfiDeficeRef>,
    pub endpoint: AirPlayEndpoint,
    pub iface: String,
    pub network_mac: MacAddr6,
    pub sink: Box<dyn Fn() -> T + Send + Sync + 'static>,
}

/// Immutable enrollment snapshot. The shared receiver must not discover a
/// replacement controller from a mutable pairing store when it starts.
struct Enrollment {
    store: HomekitStorageRef,
    controller: [u8; 16],
    public_key: [u8; 32],
    revocation: PairingRevocation,
}

impl Enrollment {
    fn current(&self) -> bool {
        if self.revocation.revoked() { return false; }
        let ids = self.store.paired_ids();
        let [id] = ids.as_slice() else { return false; };
        id.as_bytes() == &self.controller
            && self.store.find_paired_by_id(id) == Some(self.public_key)
    }
}

fn watch_healthy<T>(rx: &watch::Receiver<T>, healthy: impl Fn(&T) -> bool) -> bool {
    rx.has_changed().is_ok() && healthy(&*rx.borrow())
}

async fn wait_unhealthy<T>(rx: &mut watch::Receiver<T>, healthy: impl Fn(&T) -> bool) {
    // wait_for observes the current value, so cancelling/restarting the
    // future does not lose a terminal event. Sender loss is also failure.
    let _ = rx.wait_for(|value| !healthy(value)).await;
}

struct PeerHealth {
    listener: watch::Receiver<Result<(), ArcBox<io::Error>>>,
    advertisement: watch::Receiver<RegistrationStatus>,
}

impl PeerHealth {
    fn healthy(&self) -> bool {
        watch_healthy(&self.listener, Result::is_ok)
            && watch_healthy(&self.advertisement, |s| *s == RegistrationStatus::Active)
    }

    async fn wait_unhealthy(&mut self) {
        tokio::select! {
            _ = wait_unhealthy(&mut self.listener, Result::is_ok) => {},
            _ = wait_unhealthy(&mut self.advertisement, |s| *s == RegistrationStatus::Active) => {},
        }
    }
}

struct PreparedReceiver {
    enrollment: Enrollment,
    route: BluetoothPeerRoute,
    endpoint: AirPlayEndpoint,
    network_mac: MacAddr6,
    shared: AirPlayServerShared,
    server: AirPlayServer,
    health: Option<PeerHealth>,
}

/// One registration owner and one independent, initially unbound AirPlay
/// server per explicit peer. The physical adapter address is not synthesized.
/// This type deliberately has no start/listen/advertise API.
pub struct PreparedWirelessReceivers {
    bluetooth: BluetoothManager,
    receivers: HashMap<MacAddr6, PreparedReceiver>,
    admission: Arc<AtomicBool>,
    bluetooth_health: Option<watch::Receiver<bool>>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

impl PreparedWirelessReceivers {
    pub fn prepare<T: AirPlayReceiverSink>(
        adapter: &str,
        adapter_mac: MacAddr6,
        specs: Vec<SharedWirelessReceiverSpec<T>>,
    ) -> io::Result<Self> {
        if specs.is_empty() || adapter.trim().is_empty() {
            return Err(invalid("shared receiver group requires adapter and explicit receivers"));
        }
        let mut peers = HashSet::new();
        let mut ports = HashSet::new();
        let mut labels = HashSet::new();
        let mut serials = HashSet::new();
        let mut accessory_ids = HashSet::new();
        let mut accessory_keys = HashSet::new();
        let mut controller_ids = HashSet::new();
        let mut controller_keys = HashSet::new();
        let mut enrollments = HashMap::new();
        for spec in &specs {
            if spec.identity.bt_mac != Some(adapter_mac) || spec.identity.is_usb_transport
                || spec.identity.ncm_iface.is_some() || spec.iface.trim().is_empty()
                || spec.identity.serial_number.trim().is_empty()
                || spec.identity.serial_number == CarPlaySessionIdentity::default().serial_number {
                return Err(invalid("explicit wireless identity and physical adapter required"));
            }
            if !peers.insert(spec.peer)
                || !ports.insert(spec.endpoint.port())
                || !labels.insert(spec.endpoint.instance_name().to_ascii_lowercase())
                || !serials.insert(spec.identity.serial_number.clone())
                || !accessory_ids.insert(spec.homekit.device_id())
                || !accessory_keys.insert(spec.homekit.public_key_as_hex()) {
                return Err(invalid("duplicate receiver peer, endpoint or accessory identity"));
            }
            // A shared physical adapter does not imply a shared controller.
            // Each supplied store must contain exactly one pre-enrolled peer.
            let ids = spec.homekit.paired_ids();
            let [controller] = ids.as_slice() else {
                return Err(invalid("one pre-enrolled controller required per receiver"));
            };
            let Some(key) = spec.homekit.find_paired_by_id(controller) else {
                return Err(invalid("missing enrolled controller key"));
            };
            if controller.is_nil() || !controller_ids.insert(*controller) || !controller_keys.insert(key) {
                return Err(invalid("nil or reused controller identity"));
            }
            let revocation = spec.homekit.subscribe_revocation(controller, &key)
                .ok_or_else(|| invalid("enrollment does not support revocation"))?;
            enrollments.insert(spec.peer, Enrollment {
                store: spec.homekit.clone(),
                controller: *controller.as_bytes(),
                public_key: key,
                revocation,
            });
        }

        let admission = Arc::new(AtomicBool::new(false));
        let mut receivers = HashMap::new();
        let mut routes = Vec::new();
        for spec in specs {
            let SharedWirelessReceiverSpec { peer, identity, homekit, mfi, endpoint, iface, network_mac, sink } = spec;
            let session_mfi = mfi.clone();
            let route = BluetoothPeerRoute::new(peer, move || CarPlayServerSession::new(session_mfi.clone(), identity.clone()).0);
            let shared = AirPlayServerShared::new();
            routes.push(route.clone());
            let enrollment = enrollments.remove(&peer).ok_or_else(|| invalid("missing enrollment snapshot"))?;
            if !enrollment.current() {
                return Err(invalid("controller enrollment changed during preparation"));
            }
            let gate = admission.clone();
            let route_gate = route.clone();
            // Reuse the original subscription; never resubscribe to a
            // restored key after preparation.
            let enrolled = enrollment.revocation.clone();
            let server = AirPlayServer::new_with_endpoint(&endpoint, network_mac, &iface,
                homekit, mfi, shared.clone(), AirPlayReceiverProfile::CarPlay, sink)
                .with_pinned_carplay_controller(enrollment.controller, enrollment.public_key)?
                .with_pinned_admission(move || gate.load(Ordering::Acquire)
                    && route_gate.is_active() && !enrolled.revoked())?;
            receivers.insert(peer, PreparedReceiver { enrollment, route, endpoint, network_mac, shared, server, health: None });
        }
        let mut bluetooth = BluetoothManager::new_routed(false, adapter, routes)
            .map_err(|_| invalid("invalid strict Bluetooth routes"))?;
        let gate = admission.clone();
        bluetooth.set_connection_admission(move || gate.load(Ordering::Acquire));
        Ok(Self { bluetooth, receivers, admission, bluetooth_health: None })
    }

    pub fn len(&self) -> usize { self.receivers.len() }
    pub fn is_empty(&self) -> bool { self.receivers.is_empty() }
    pub fn endpoint(&self, peer: MacAddr6) -> Option<&AirPlayEndpoint> {
        self.receivers.get(&peer).map(|r| &r.endpoint)
    }
    /// Return the original controller UUID bytes and Ed25519 PUBLIC key only
    /// while the dedicated store still matches. This is an enrollment check,
    /// not proof of the identity of any network or Bluetooth connection.
    /// The prepared server uses this exact snapshot for PairVerify.
    pub fn current_enrollment(&self, peer: MacAddr6) -> Option<([u8; 16], [u8; 32])> {
        let e = &self.receivers.get(&peer)?.enrollment;
        e.current().then_some((e.controller, e.public_key))
    }

    pub fn has_session(&self, peer: MacAddr6) -> bool {
        self.receivers.get(&peer).is_some_and(|r| r.shared.borrow().is_some())
    }

    /// Preflight only: refuse ambiguous accessory device IDs, even when
    /// distinct service labels, UUIDs, and ports have been configured.
    /// Passing this check does not establish physical iPhone compatibility.
    pub fn validate_activation(&self) -> io::Result<()> {
        if self.receivers.values().any(|r| !r.enrollment.current() || !r.route.is_active()) {
            return Err(invalid("receiver enrollment no longer valid"));
        }
        let ids: Vec<_> = self.receivers.iter().map(|(peer, r)| (*peer, r.network_mac)).collect();
        super::shared_activation::plan(&ids).map(|_| ())
    }

    /// Prepare an explicit activation plan for this prepared group.
    /// No radio, listener, advertisement or Bluetooth registration is started.
    pub fn prepare_activation(&self) -> io::Result<shared_activation::ActivationPlan> {
        self.validate_activation()?;
        let ids: Vec<_> = self.receivers.iter().map(|(peer, r)| (*peer, r.network_mac)).collect();
        shared_activation::plan(&ids)
    }

    /// Commit a prepared plan. On any failure, routes are revoked and every
    /// attempted step is rolled back in reverse (including the failing step).
    /// Successful commit leaves the group owned by the caller; admission opens
    /// only after live Bluetooth/advertisement/listener health is observed.
    pub async fn commit_activation(self, plan: shared_activation::ActivationPlan) -> io::Result<Self> {
        let mut group = shared_activation::transaction(self, plan).await?;
        group.bluetooth_health = group.bluetooth.subscribe_iap2_registration();
        for receiver in group.receivers.values_mut() {
            receiver.health = receiver.server.subscribe_listener()
                .zip(receiver.server.subscribe_advertisement())
                .map(|(listener, advertisement)| PeerHealth { listener, advertisement });
        }
        if let Err(error) = group.open_admission() {
            group.shutdown().await;
            return Err(error);
        }
        Ok(group)
    }

    // Real candidate adapter is intentionally not exposed or invoked yet.
    // A subsequent physical-validation entry point must own this group and
    // drive readiness, listener health, enrollment and teardown events.
    #[allow(dead_code)]
    async fn activate_candidate(self) -> io::Result<Self> {
        let plan = self.prepare_activation()?;
        self.commit_activation(plan).await
    }

    fn open_admission(&self) -> io::Result<()> {
        self.validate_activation()?;
        if !self.bluetooth_health.as_ref().is_some_and(|rx| watch_healthy(rx, |v| *v))
            || self.receivers.values().any(|r| !r.health.as_ref().is_some_and(PeerHealth::healthy)) {
            return Err(invalid("candidate lost admission prerequisites"));
        }
        self.admission.store(true, Ordering::Release);
        Ok(())
    }

    /// Event-driven owner reconciliation. Revoke every affected route
    /// before awaiting any server shutdown, leaving other peers untouched.
    pub async fn reconcile_revocations(&mut self) -> usize {
        let revoked: Vec<_> = self.receivers.iter().filter_map(|(peer, receiver)| {
            receiver.enrollment.revocation.revoked().then_some(*peer)
        }).collect();
        self.remove_all(revoked).await
    }

    /// Drive from sleep() in the eventual live owner. Peer transport loss
    /// is isolated; shared registration loss closes every route first.
    pub async fn reconcile_health(&mut self) -> usize {
        if self.bluetooth_health.as_ref().is_some_and(|rx| !watch_healthy(rx, |v| *v)) {
            let count = self.receivers.len();
            self.shutdown().await;
            return count;
        }
        let failed: Vec<_> = self.receivers.iter().filter_map(|(peer, receiver)| {
            (receiver.enrollment.revocation.revoked()
                || receiver.health.as_ref().is_some_and(|health| !health.healthy())).then_some(*peer)
        }).collect();
        self.remove_all(failed).await
    }

    async fn remove_all(&mut self, revoked: Vec<MacAddr6>) -> usize {
        for peer in &revoked {
            if let Some(receiver) = self.receivers.get(peer) {
                receiver.route.deactivate();
            }
        }
        for peer in &revoked {
            self.remove(*peer).await;
        }
        revoked.len()
    }

    /// Revoke only this route; the shared registration and remaining receivers
    /// stay owned by the group. Re-enrollment requires a newly prepared group.
    pub async fn revoke_peer(&mut self, peer: MacAddr6) -> bool { self.remove(peer).await }

    /// Revoke only this route; the shared registration and remaining receivers
    /// stay owned by the group. Re-enrollment requires a newly prepared group.
    pub async fn remove(&mut self, peer: MacAddr6) -> bool {
        let Some(mut receiver) = self.receivers.remove(&peer) else { return false; };
        receiver.route.deactivate();
        receiver.server.shutdown().await;
        if self.receivers.is_empty() && self.bluetooth_health.is_some() {
            self.admission.store(false, Ordering::Release);
            self.bluetooth_health = None;
            self.bluetooth.shutdown().await;
        }
        true
    }

    pub async fn shutdown(&mut self) {
        self.invalidate_routes();
        self.bluetooth_health = None;
        self.bluetooth.shutdown().await;
        for (_, mut receiver) in self.receivers.drain() {
            receiver.server.shutdown().await;
        }
    }
}

impl EventSleeper for PreparedWirelessReceivers {
    async fn sleep(&mut self) -> Option<EventToken> {
        if self.receivers.is_empty() { return None; }
        let waits: Vec<_> = self.receivers.values_mut().map(|r| Box::pin(async move {
            match &mut r.health {
                Some(health) => tokio::select! {
                    _ = r.enrollment.revocation.sleep() => {},
                    _ = health.wait_unhealthy() => {},
                },
                None => { r.enrollment.revocation.sleep().await; }
            }
        })).collect();
        tokio::select! {
            _ = futures::future::select_all(waits) => {},
            _ = async {
                match &mut self.bluetooth_health {
                    Some(rx) => wait_unhealthy(rx, |v| *v).await,
                    None => std::future::pending::<()>().await,
                }
            } => {},
        }
        Some(EventToken(1))
    }
}

impl Backend for PreparedWirelessReceivers {
    async fn apply(&mut self, step: Step) -> io::Result<()> {
        self.validate_activation()?;
        match step {
            Step::Bind(peer) => self.receivers.get_mut(&peer).ok_or_else(|| invalid("unknown receiver"))?.server.bind().await,
            Step::Advertise(peer) => self.receivers.get_mut(&peer).ok_or_else(|| invalid("unknown receiver"))?.server.start_advertise(),
            Step::RegisterBluetooth => self.bluetooth.start().await.map_err(|e| io::Error::other(e.to_string())),
        }
    }

    fn registrations(&self) -> Vec<tokio::sync::watch::Receiver<catplay_bonjour::RegistrationStatus>> {
        self.receivers.values().filter_map(|r| r.server.subscribe_advertisement()).collect()
    }

    fn invalidate_routes(&mut self) {
        self.admission.store(false, Ordering::Release);
        for receiver in self.receivers.values() {
            receiver.route.deactivate();
        }
    }

    async fn undo(&mut self, step: Step) {
        match step {
            Step::RegisterBluetooth => self.bluetooth.shutdown().await,
            Step::Advertise(peer) => {
                if let Some(receiver) = self.receivers.get_mut(&peer) { receiver.server.stop_advertising(); }
            }
            Step::Bind(peer) => {
                if let Some(receiver) = self.receivers.get_mut(&peer) { receiver.server.shutdown().await; }
            }
        }
    }
}

impl Drop for PreparedWirelessReceivers {
    fn drop(&mut self) {
        self.invalidate_routes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::rtsp_frame::RtspError;
    use catplay_hap::HomekitStorageFile;
    use catplay_util::{EventReconciler, EventSleeper};

    struct NullSink;
    impl AsyncShutdown for NullSink {}
    impl EventSleeper for NullSink {}
    impl EventReconciler for NullSink { type Error = RtspError; }
    #[async_trait::async_trait]
    impl AirPlayReceiverSink for NullSink {}

    fn mac(n: u8) -> MacAddr6 { MacAddr6::new(2, 1, 2, 3, 4, n) }

    fn spec(n: u8) -> SharedWirelessReceiverSpec<NullSink> {
        let homekit = HomekitStorageFile::memory();
        homekit.add_paired(format!("00000000-0000-0000-0000-{n:012}").parse().unwrap(), [n; 32]).unwrap();
        SharedWirelessReceiverSpec {
            peer: mac(n),
            identity: CarPlaySessionIdentity { bt_mac: Some(mac(0)), serial_number: format!("test-{n}"), ..Default::default() },
            homekit,
            mfi: None,
            endpoint: AirPlayEndpoint::new(5000 + u16::from(n), &format!("receiver-{n}")).unwrap(),
            iface: "fake-interface".into(),
            network_mac: mac(0),
            sink: Box::new(|| NullSink),
        }
    }

    #[tokio::test]
    async fn runtime_health_removes_failed_peer_and_closes_group_on_registration_loss() {
        use std::time::Duration;
        let a = spec(1);
        let mut b = spec(2);
        b.network_mac = mac(8);
        let mut group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).unwrap();
        let route_a = group.receivers[&mac(1)].route.clone();
        let route_b = group.receivers[&mac(2)].route.clone();
        let (bt_tx, bt_rx) = watch::channel(true);
        group.bluetooth_health = Some(bt_rx);
        let mut owners = HashMap::new();
        for (peer, r) in &mut group.receivers {
            let (listener, listener_rx) = watch::channel(Ok(()));
            let (advertisement, advertisement_rx) = watch::channel(RegistrationStatus::Active);
            r.health = Some(PeerHealth { listener: listener_rx, advertisement: advertisement_rx });
            owners.insert(*peer, (listener, advertisement));
        }
        group.open_admission().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10),group.sleep()).await.is_err());
        // A clean task exit drops its sender, even without an error.
        owners.remove(&mac(1));
        assert!(tokio::time::timeout(Duration::from_secs(1),group.sleep()).await.unwrap().is_some());
        assert_eq!(group.reconcile_health().await,1);
        assert!(!route_a.is_active());
        assert!(route_b.is_active());
        assert!(group.admission.load(Ordering::Acquire));
        bt_tx.send_replace(false);
        assert!(tokio::time::timeout(Duration::from_secs(1),group.sleep()).await.unwrap().is_some());
        assert_eq!(group.reconcile_health().await,1);
        assert!(!route_b.is_active());
        assert!(!group.admission.load(Ordering::Acquire));
        assert!(group.is_empty());
    }

    #[tokio::test]
    async fn admission_requires_live_registration_and_all_peer_health() {
        let a = spec(1);
        let mut b = spec(2);
        b.network_mac = mac(8);
        let mut group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).unwrap();
        assert!(group.open_admission().is_err());
        let (bt_tx, bt_rx) = watch::channel(true);
        group.bluetooth_health = Some(bt_rx);
        assert!(group.open_admission().is_err());
        let owners: Vec<_> = group.receivers.values_mut().map(|r| {
            let (listener, listener_rx) = watch::channel(Ok(()));
            let (advertisement, advertisement_rx) = watch::channel(RegistrationStatus::Active);
            r.health = Some(PeerHealth { listener: listener_rx, advertisement: advertisement_rx });
            (listener, advertisement)
        }).collect();
        bt_tx.send_replace(false);
        assert!(group.open_admission().is_err());
        assert!(!group.admission.load(Ordering::Acquire));
        // Even a sender closed with a last value of true is unhealthy.
        let (bt_tx, bt_rx) = watch::channel(true);
        group.bluetooth_health = Some(bt_rx);
        drop(bt_tx);
        assert!(group.open_admission().is_err());
        assert!(!group.admission.load(Ordering::Acquire));
        let routes: Vec<_> = group.receivers.values().map(|r| r.route.clone()).collect();
        assert_eq!(group.reconcile_health().await, 2);
        assert!(routes.iter().all(|route| !route.is_active()));
        assert!(group.is_empty());
        drop(owners);
    }

    #[tokio::test]
    async fn independent_prepared_receivers_remove_only_selected_route() {
        let a = spec(1);
        let b = spec(2);
        let mut group = PreparedWirelessReceivers::prepare("fake-adapter", mac(0), vec![a,b]).unwrap();
        let route_a = group.receivers.get(&mac(1)).unwrap().route.clone();
        let route_b = group.receivers.get(&mac(2)).unwrap().route.clone();
        assert_eq!(group.len(), 2);
        assert_eq!(group.endpoint(mac(2)).unwrap().port(), 5002);
        assert!(!group.has_session(mac(1)));
        assert!(group.remove(mac(1)).await);
        assert!(!route_a.is_active());
        assert!(route_b.is_active());
        assert!(!group.remove(mac(1)).await);
        assert_eq!(group.len(), 1);
        group.shutdown().await;
        assert!(!route_b.is_active());
        assert!(group.is_empty());
    }

    #[test]
    fn enrollment_snapshot_rejects_replacement_and_extra_controller() {
        let a = spec(1);
        let b = spec(2);
        let a_store = a.homekit.clone();
        let b_store = b.homekit.clone();
        let id_a = a_store.paired_ids()[0];
        let id_b = b_store.paired_ids()[0];
        let group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).unwrap();
        assert_eq!(group.current_enrollment(mac(1)), Some((*id_a.as_bytes(), [1;32])));
        assert_eq!(group.current_enrollment(mac(2)), Some((*id_b.as_bytes(), [2;32])));
        assert!(group.current_enrollment(mac(9)).is_none());
        a_store.add_paired(id_a, [9;32]).unwrap();
        assert!(group.current_enrollment(mac(1)).is_none());
        assert!(group.current_enrollment(mac(2)).is_some());
        b_store.add_paired(id_a, [3;32]).unwrap();
        assert!(group.current_enrollment(mac(2)).is_none());
    }

    #[tokio::test]
    async fn revocation_wakes_group_and_removes_only_original_route() {
        use std::time::Duration;
        let a = spec(1);
        let mut b = spec(2);
        b.network_mac = mac(8);
        let store = a.homekit.clone();
        let id = store.paired_ids()[0];
        let mut group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).unwrap();
        assert!(group.validate_activation().is_ok());
        let route_a = group.receivers[&mac(1)].route.clone();
        let route_b = group.receivers[&mac(2)].route.clone();
        assert!(tokio::time::timeout(Duration::from_millis(10), group.sleep()).await.is_err());
        store.add_paired(id,[9;32]).unwrap();
        store.add_paired(id,[1;32]).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), group.sleep()).await.unwrap().is_some());
        assert!(group.current_enrollment(mac(1)).is_none());
        assert_eq!(group.reconcile_revocations().await,1);
        assert!(!route_a.is_active());
        assert!(route_b.is_active());
        assert_eq!(group.len(),1);
        assert_eq!(group.reconcile_revocations().await,0);
        group.shutdown().await;
    }

    #[test]
    fn shared_network_id_is_not_activation_ready() {
        let group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![spec(1),spec(2)]).unwrap();
        assert!(group.validate_activation().is_err());
        assert!(group.prepare_activation().is_err());
    }

    #[test]
    fn prepare_activation_is_explicit_and_audits_distinct_endpoint_routing() {
        let mut b = spec(2);
        b.network_mac = mac(8);
        let a = spec(1);
        let a_store = a.homekit.clone();
        let id = a_store.paired_ids()[0];
        let group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).unwrap();
        // Distinct service labels/ports and explicit per-peer endpoints (no shared port/label).
        assert_eq!(group.endpoint(mac(1)).unwrap().instance_name(), "receiver-1");
        assert_eq!(group.endpoint(mac(2)).unwrap().instance_name(), "receiver-2");
        assert_eq!(group.endpoint(mac(1)).unwrap().port(), 5001);
        assert_eq!(group.endpoint(mac(2)).unwrap().port(), 5002);
        let plan = group.prepare_activation().unwrap();
        assert_eq!(plan.steps(), &[
            super::shared_activation::Step::Bind(mac(1)),
            super::shared_activation::Step::Bind(mac(2)),
            super::shared_activation::Step::Advertise(mac(1)),
            super::shared_activation::Step::Advertise(mac(2)),
            super::shared_activation::Step::RegisterBluetooth,
        ]);
        // Enrollment mutation after preparation invalidates prepare; no resurrection.
        a_store.add_paired(id, [9;32]).unwrap();
        assert!(group.prepare_activation().is_err());
        assert!(group.validate_activation().is_err());
        assert!(group.current_enrollment(mac(1)).is_none());
        assert!(group.current_enrollment(mac(2)).is_some());
    }

    #[tokio::test]
    async fn revocation_is_scoped_and_not_resurrected_by_restored_key() {
        let a = spec(1);
        let mut b = spec(2);
        b.network_mac = mac(8);
        let store = a.homekit.clone();
        let id = store.paired_ids()[0];
        let mut group = PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).unwrap();
        let route_a = group.receivers[&mac(1)].route.clone();
        let route_b = group.receivers[&mac(2)].route.clone();
        store.unpair(&id).unwrap();
        assert!(group.revoke_peer(mac(1)).await);
        assert!(!route_a.is_active());
        assert!(route_b.is_active());
        // Restoring the original key must not resurrect the removed route.
        store.add_paired(id, [1;32]).unwrap();
        assert!(group.current_enrollment(mac(1)).is_none());
        assert_eq!(group.reconcile_revocations().await, 0);
        assert!(!route_a.is_active());
        assert!(route_b.is_active());
    }

    #[test]
    fn reject_colliding_or_unenrolled_receiver_specs() {
        let a = spec(1);
        let mut b = spec(2);
        b.endpoint = AirPlayEndpoint::new(5002, "RECEIVER-1").unwrap();
        assert!(PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).is_err());
        let a = spec(1);
        let mut b = spec(2);
        b.homekit = a.homekit.clone();
        assert!(PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).is_err());
        let mut a = spec(1);
        a.homekit = HomekitStorageFile::memory();
        assert!(PreparedWirelessReceivers::prepare("fake", mac(0), vec![a]).is_err());
        let mut a = spec(1);
        a.identity.bt_mac = Some(mac(9));
        assert!(PreparedWirelessReceivers::prepare("fake", mac(0), vec![a]).is_err());
        let a = spec(1);
        let b = spec(1);
        assert!(PreparedWirelessReceivers::prepare("fake", mac(0), vec![a,b]).is_err());
    }
}
