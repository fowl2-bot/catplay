use std::{
    collections::HashMap,
    marker::PhantomData,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use dbus::MethodErr;
use dbus::arg::{RefArg, Variant};
use dbus::nonblock::Proxy;
use dbus_crossroads::Crossroads;
use log::{debug, warn};
use tokio::sync::oneshot;
use tokio::time;

use crate::{BluetoothBackend, backend_metrics, bluez_parse_path, metrics::elapsed_ms};

type ArcMutexOption<T> = Arc<Mutex<Option<T>>>;
type ArcMutex<T> = Arc<Mutex<T>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingKind {
    NumericComparison,
    JustWorks,
}

#[derive(Clone, Debug)]
pub struct PairingRequest {
    pub hci: String,
    pub remote_mac: String,
    pub remote_name: Option<String>,
    /// Numeric comparison passkey. Zero and meaningless for `PairingKind::JustWorks`.
    pub passkey: u32,
    pub kind: PairingKind,
    responder: ArcMutexOption<oneshot::Sender<bool>>,
}

impl PairingRequest {
    pub(crate) fn new(
        hci: String,
        remote_mac: String,
        remote_name: Option<String>,
        passkey: u32,
        kind: PairingKind,
    ) -> (Self, oneshot::Receiver<bool>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                hci,
                remote_mac,
                remote_name,
                passkey,
                kind,
                responder: Arc::new(Mutex::new(Some(tx))),
            },
            rx,
        )
    }

    pub fn is_just_works(&self) -> bool {
        self.kind == PairingKind::JustWorks
    }

    /// Clones of the same pending confirmation share a responder. A new request
    /// with identical name, address and PIN is still a different confirmation.
    pub fn same_request(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.responder, &other.responder)
    }

    pub fn accept(self) {
        self.resolve(true)
    }

    pub fn reject(self) {
        self.resolve(false)
    }

    pub fn is_resolved(&self) -> bool {
        let responder = self.responder.lock().unwrap();
        responder.as_ref().is_none_or(|tx| tx.is_closed())
    }

    pub fn resolve(self, accept: bool) {
        debug!("ResolvePending: {} {} {}", &self.hci, &self.remote_mac, accept);

        let mut responder = self.responder.lock().unwrap();
        let Some(responder): Option<oneshot::Sender<bool>> = responder.take() else {
            return;
        };

        let _ = responder.send(accept);
    }
}

type JustWorksGate = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

fn deny_all_just_works(_: &str, _: &str) -> bool {
    false
}

#[derive(Clone)]
pub struct PairingStore {
    pending: ArcMutexOption<PairingRequest>,
    just_works_gate: Arc<Mutex<JustWorksGate>>,
}

impl Default for PairingStore {
    fn default() -> Self {
        Self {
            pending: Arc::new(Mutex::new(None)),
            // Secure default: standard Just Works is rejected unless an explicit
            // bounded re-pair window is installed by the receiver flow.
            just_works_gate: Arc::new(Mutex::new(Arc::new(deny_all_just_works))),
        }
    }
}

pub type BluezPinAgentStore = PairingStore;

impl PairingStore {
    /// Gets a copy of pending pairing request.
    ///
    /// Next calls will continue to return a copy of the same request, unless it's accepted or cancelled.
    pub fn get_pending(&self) -> Option<PairingRequest> {
        self.pending
            .lock()
            .unwrap()
            .as_ref()
            .cloned()
            .take_if(|p| !p.is_resolved())
    }

    /// Restricts standard Just Works authorization to an explicit policy.
    /// The callback receives `(adapter, remote_mac)` and must return true only
    /// for explicitly authorized, bounded re-pair windows. It must never be used
    /// to auto-confirm numeric comparison.
    pub fn set_just_works_gate(&self, gate: impl Fn(&str, &str) -> bool + Send + Sync + 'static) {
        *self.just_works_gate.lock().unwrap() = Arc::new(gate);
    }

    pub(crate) fn just_works_allowed(&self, adapter: &str, remote_mac: &str) -> bool {
        let gate = self.just_works_gate.lock().unwrap().clone();
        gate(adapter, remote_mac)
    }

    pub(crate) fn resolve_if_current(&self, expected: &PairingRequest, accept: bool) -> bool {
        let pending = self.pending.lock().unwrap();
        let Some(req) = pending
            .as_ref()
            .filter(|req| req.same_request(expected) && !req.is_resolved())
        else {
            return false;
        };
        let mut responder = req.responder.lock().unwrap();
        responder.take().is_some_and(|tx| tx.send(accept).is_ok())
    }

    pub(crate) fn store(&self, req: PairingRequest) {
        let mut pending = self.pending.lock().unwrap();
        *pending = Some(req);
    }
}

/// Bounded, explicit Just Works re-pair window for a single authorized peer.
/// It never allows numeric-comparison auto-confirmation and never grants trust.
#[derive(Clone, Default)]
pub struct JustWorksRepairWindow {
    inner: Arc<Mutex<Option<(String, Instant)>>>,
}

impl JustWorksRepairWindow {
    pub fn open(&self, remote_mac: &str, duration: Duration) {
        let normalized = normalize_mac(remote_mac);
        *self.inner.lock().unwrap() = Some((normalized, Instant::now() + duration));
    }

    pub fn close(&self) {
        *self.inner.lock().unwrap() = None;
    }

    pub fn allows(&self, remote_mac: &str) -> bool {
        let mut guard = self.inner.lock().unwrap();
        let Some((allowed, deadline)) = guard.as_ref() else {
            return false;
        };
        if Instant::now() >= *deadline {
            *guard = None;
            return false;
        }
        normalize_mac(remote_mac) == *allowed
    }

    pub fn gate(&self) -> impl Fn(&str, &str) -> bool + Send + Sync + 'static {
        let window = self.clone();
        move |_adapter, remote_mac| window.allows(remote_mac)
    }
}

fn normalize_mac(mac: &str) -> String {
    mac.trim().to_ascii_lowercase()
}

struct ActivePairing {
    started: Instant,
    token: u64,
    monitoring: bool,
}

#[derive(Default)]
struct PairingTrackerState {
    next_token: u64,
    active: HashMap<String, ActivePairing>,
}

#[derive(Default)]
struct PairingTracker {
    state: Mutex<PairingTrackerState>,
}

impl PairingTracker {
    fn begin(&self, device: &str) -> (u64, Instant) {
        let mut state = self.state.lock().unwrap();
        if let Some(active) = state.active.get(device) {
            return (active.token, active.started);
        }
        state.next_token = state.next_token.wrapping_add(1);
        let token = state.next_token;
        let started = Instant::now();
        state.active.insert(
            device.to_owned(),
            ActivePairing {
                started,
                token,
                monitoring: false,
            },
        );
        (token, started)
    }

    fn current(&self, device: &str) -> Option<(u64, Instant)> {
        let state = self.state.lock().unwrap();
        state.active.get(device).map(|active| (active.token, active.started))
    }

    fn begin_monitor(&self, device: &str) -> Option<(u64, Instant)> {
        let mut state = self.state.lock().unwrap();
        let active = state.active.get_mut(device)?;
        if active.monitoring {
            return None;
        }
        active.monitoring = true;
        Some((active.token, active.started))
    }

    fn finish(&self, device: &str, token: u64, success: bool) -> bool {
        let started = {
            let mut state = self.state.lock().unwrap();
            let Some(active) = state.active.get(device) else {
                return false;
            };
            if active.token != token {
                return false;
            }
            let started = active.started;
            state.active.remove(device);
            started
        };
        backend_metrics(BluetoothBackend::Bluez).record_pairing(success, elapsed_ms(started));
        true
    }

    fn fail(&self, device: &str, started: Instant) {
        if let Some((token, _)) = self.current(device) {
            if self.finish(device, token, false) {
                return;
            }
        }
        backend_metrics(BluetoothBackend::Bluez).record_pairing(false, elapsed_ms(started));
    }
}

pub struct BluezPinAgent {
    release_callback: ArcMutex<dyn FnMut() + Send + 'static>,
    pending: BluezPinAgentStore,
    released: Arc<AtomicBool>,
    pairings: Arc<PairingTracker>,
}

impl BluezPinAgent {
    fn variant<T: RefArg + 'static>(value: T) -> Variant<Box<dyn RefArg + 'static>> {
        Variant(Box::new(value))
    }

    fn get_remote_name(device: &str) -> Option<String> {
        let conn = dbus::blocking::Connection::new_system().ok()?;
        let proxy = conn.with_proxy("org.bluez", device, Duration::from_millis(800));

        let get_prop = |key: &str| -> Option<String> {
            let value: Result<(dbus::arg::Variant<Box<dyn dbus::arg::RefArg + 'static>>,), dbus::Error> =
                proxy.method_call("org.freedesktop.DBus.Properties", "Get", ("org.bluez.Device1", key.to_string()));
            let (value,) = value.ok()?;
            value.0.as_str().map(ToString::to_string)
        };

        get_prop("Alias").or_else(|| get_prop("Name"))
    }

    fn spawn_trust_monitor(device: String, tracker: Arc<PairingTracker>, token: u64) {
        // iOS can reject connections when busy, and without Trusted=true, BlueZ will permanently wipe link keys
        // on such rejected connection
        tokio::spawn(async move {
            if let Err(err) = Self::trust_after_pairing(device.clone(), tracker, token).await {
                warn!("Failed to mark paired device as trusted {device}: {err}");
            }
        });
    }

    async fn trust_after_pairing(device: String, tracker: Arc<PairingTracker>, token: u64) -> Result<(), dbus::Error> {
        let (resource, conn) = match dbus_tokio::connection::new_system_sync() {
            Ok(connection) => connection,
            Err(err) => {
                tracker.finish(&device, token, false);
                return Err(err);
            }
        };
        let resource_task = tokio::spawn(async move {
            let _ = resource.await;
        });

        let proxy = Proxy::new("org.bluez", device.clone(), Duration::from_secs(2), conn);

        for attempt in 0..40 {
            // BlueZ has no key-saved agent callback; Device1 Paired/Bonded is
            // the backend's confirmation that the bond was actually persisted.
            if Self::device_is_paired_or_bonded(&proxy).await {
                tracker.finish(&device, token, true);
                let set_trusted: Result<(), dbus::Error> = proxy
                    .method_call(
                        "org.freedesktop.DBus.Properties",
                        "Set",
                        ("org.bluez.Device1", "Trusted".to_string(), Self::variant(true)),
                    )
                    .await;

                resource_task.abort();
                set_trusted?;
                debug!("Marked paired device as trusted: {device}");
                return Ok(());
            }

            if attempt == 0 {
                debug!("Waiting for BlueZ pairing state before trusting {device}");
            }
            time::sleep(Duration::from_millis(250)).await;
        }

        resource_task.abort();
        tracker.finish(&device, token, false);
        warn!("Timed out waiting for BlueZ pairing state before trusting {device}");
        Ok(())
    }

    async fn device_is_paired_or_bonded(proxy: &Proxy<'_, Arc<dbus::nonblock::SyncConnection>>) -> bool {
        Self::get_device_bool(proxy, "Bonded")
            .await
            .unwrap_or(false)
            || Self::get_device_bool(proxy, "Paired")
                .await
                .unwrap_or(false)
    }

    async fn get_device_bool(proxy: &Proxy<'_, Arc<dbus::nonblock::SyncConnection>>, key: &str) -> Result<bool, dbus::Error> {
        let (value,): (Variant<Box<dyn RefArg + 'static>>,) = proxy
            .method_call("org.freedesktop.DBus.Properties", "Get", ("org.bluez.Device1", key.to_string()))
            .await?;

        Ok(value.0.as_i64().unwrap_or(0) != 0)
    }

    pub fn new(release_callback: impl FnMut() + Send + 'static) -> (Self, BluezPinAgentStore) {
        let agent = BluezPinAgentStore::default();
        let me = Self {
            release_callback: Arc::new(Mutex::new(release_callback)),
            pending: agent.clone(),
            released: Arc::new(AtomicBool::new(false)),
            pairings: Arc::new(PairingTracker::default()),
        };
        (me, agent)
    }

    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    fn authorize_service(&self, device: &str, uuid: &str) {
        debug!("AuthorizeService {} {}", device, uuid)
    }

    fn request_pin_code(&self, device: &str) -> Result<String, MethodErr> {
        let started = Instant::now();
        debug!("RequestPinCode for device: {}", device);
        self.pairings.fail(device, started);
        Err(MethodErr::failed("legacy pairing requested"))
    }

    fn request_passkey(&self, device: &str) -> Result<u32, MethodErr> {
        let started = Instant::now();
        debug!("RequestPasskey for device: {}", device);
        self.pairings.fail(device, started);
        Err(MethodErr::failed("legacy pairing requested"))
    }

    fn display_passkey(&self, device: &str, passkey: u32) -> Result<(), MethodErr> {
        let started = Instant::now();
        debug!("DisplayPasskey for device {}: {}", device, passkey);
        self.pairings.fail(device, started);
        Err(MethodErr::failed("legacy pairing requested"))
    }

    fn display_pin_code(&self, device: &str, pincode: &str) -> Result<(), MethodErr> {
        let started = Instant::now();
        debug!("DisplayPinCode for device {}: {}", device, pincode);
        self.pairings.fail(device, started);
        Err(MethodErr::failed("legacy pairing requested"))
    }

    fn begin_request_confirmation(&self, device: &str, passkey: u32) -> Result<oneshot::Receiver<bool>, MethodErr> {
        debug!("RequestConfirmation received");
        let remote = bluez_parse_path(device);
        let Some((hci, remote_mac)) = remote else {
            debug!("invalid path: {}", device);
            return Err(MethodErr::failed("unparsable remote"));
        };

        let (req, rx) = PairingRequest::new(hci, remote_mac, Self::get_remote_name(device), passkey, PairingKind::NumericComparison);
        self.pending.store(req);

        Ok(rx)
    }

    fn request_authorization(&self, device: &str) -> Result<(), MethodErr> {
        let started = Instant::now();
        debug!("RequestAuthorization for device {}", device);
        let result = (|| {
            let Some((adapter, remote_mac)) = bluez_parse_path(device) else {
                return Err(MethodErr::failed("unparsable remote"));
            };
            if !self.pending.just_works_allowed(&adapter, &remote_mac) {
                warn!("Rejected Just Works authorization outside explicit pairing window for {remote_mac} on {adapter}");
                return Err(MethodErr::from((
                    "org.bluez.Error.Rejected",
                    "Just Works pairing requires explicit bounded authorization",
                )));
            }
            Ok(())
        })();
        if result.is_err() {
            self.pairings.fail(device, started);
            return result;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = self.pairings.begin(device);
            if let Some((token, _)) = self.pairings.begin_monitor(device) {
                let tracker = self.pairings.clone();
                let device = device.to_owned();
                handle.spawn(async move {
                    if let Err(err) = Self::trust_after_pairing(device.clone(), tracker, token).await {
                        warn!("Failed to mark paired device as trusted {device}: {err}");
                    }
                });
            }
        }
        result
    }

    fn cancel(&self) {
        debug!("Cancel received");
        let Some(req) = self.pending.get_pending() else {
            return;
        };
        req.reject();
    }

    fn release(&self) {
        debug!("Release received");
        self.released.store(true, Ordering::Release);
        (self.release_callback.lock().unwrap())();
    }
}

pub(crate) fn register_pin_agent_interface(cr: &mut Crossroads, path: &'static str, agent: BluezPinAgent) {
    let iface = cr.register("org.bluez.Agent1", |b| {
        b.method(
            "AuthorizeService",
            ("device", "uuid"),
            (),
            |_, agent: &mut BluezPinAgent, (device, uuid): (dbus::Path<'static>, String)| {
                let device = device.to_string();
                agent.authorize_service(&device, &uuid);
                Ok(())
            },
        );

        b.method(
            "RequestPinCode",
            ("device",),
            ("pin_code",),
            |_, agent: &mut BluezPinAgent, (device,): (dbus::Path<'static>,)| {
                let pin_code = agent.request_pin_code(&device.to_string())?;
                Ok((pin_code,))
            },
        );

        b.method(
            "RequestPasskey",
            ("device",),
            ("passkey",),
            |_, agent: &mut BluezPinAgent, (device,): (dbus::Path<'static>,)| {
                let passkey = agent.request_passkey(&device.to_string())?;
                Ok((passkey,))
            },
        );

        b.method(
            "DisplayPasskey",
            ("device", "passkey"),
            (),
            |_, agent: &mut BluezPinAgent, (device, passkey): (dbus::Path<'static>, u32)| {
                agent.display_passkey(&device.to_string(), passkey)?;
                Ok(())
            },
        );

        b.method(
            "DisplayPinCode",
            ("device", "pin_code"),
            (),
            |_, agent: &mut BluezPinAgent, (device, pin_code): (dbus::Path<'static>, String)| {
                agent.display_pin_code(&device.to_string(), &pin_code)?;
                Ok(())
            },
        );

        b.method_with_cr_async(
            "RequestConfirmation",
            ("device", "passkey"),
            (),
            |mut ctx, cr, (device, passkey): (dbus::Path<'static>, u32)| {
                let started = Instant::now();
                let device_s = device.to_string();
                let (rx, tracker, token) = match cr.data_mut::<BluezPinAgent>(ctx.path()) {
                    Some(agent) => {
                        let (token, _) = agent.pairings.begin(&device_s);
                        let rx = agent.begin_request_confirmation(&device_s, passkey);
                        (rx, Some(agent.pairings.clone()), token)
                    }
                    None => (Err(MethodErr::no_path(ctx.path())), None, 0),
                };

                async move {
                    let result = match rx {
                        Ok(rx) => match rx.await {
                            Ok(true) => {
                                if let Some(tracker) = tracker.clone() {
                                    if let Some((token, _)) = tracker.begin_monitor(&device_s) {
                                        BluezPinAgent::spawn_trust_monitor(device_s.clone(), tracker.clone(), token);
                                    }
                                }
                                Ok(())
                            }
                            Ok(false) => {
                                if let Some(tracker) = tracker.as_ref() {
                                    tracker.finish(&device_s, token, false);
                                } else {
                                    backend_metrics(BluetoothBackend::Bluez).record_pairing(false, elapsed_ms(started));
                                }
                                Err(MethodErr::failed("User rejected"))
                            }
                            Err(_) => {
                                if let Some(tracker) = tracker.as_ref() {
                                    tracker.finish(&device_s, token, false);
                                } else {
                                    backend_metrics(BluetoothBackend::Bluez).record_pairing(false, elapsed_ms(started));
                                }
                                Err(MethodErr::failed("agent dropped"))
                            }
                        },
                        Err(err) => {
                            if let Some(tracker) = tracker.as_ref() {
                                tracker.finish(&device_s, token, false);
                            } else {
                                backend_metrics(BluetoothBackend::Bluez).record_pairing(false, elapsed_ms(started));
                            }
                            Err(err)
                        }
                    };

                    ctx.reply(result);
                    PhantomData::<()>
                }
            },
        );

        b.method(
            "RequestAuthorization",
            ("device",),
            (),
            |_, agent: &mut BluezPinAgent, (device,): (dbus::Path<'static>,)| {
                agent.request_authorization(&device.to_string())
            },
        );

        b.method("Cancel", (), (), |_, agent: &mut BluezPinAgent, _: ()| {
            agent.cancel();
            Ok(())
        });

        b.method("Release", (), (), |_, agent: &mut BluezPinAgent, _: ()| {
            agent.release();
            Ok(())
        });
    });

    cr.insert(path, &[iface], agent);
}

#[cfg(test)]
mod pairing_identity_tests {
    use super::*;

    fn request() -> (PairingRequest, oneshot::Receiver<bool>) {
        let (tx, rx) = oneshot::channel();
        (
            PairingRequest {
                hci: "hci0".into(),
                remote_mac: "fixture".into(),
                remote_name: Some("fixture".into()),
                passkey: 123456,
                kind: PairingKind::NumericComparison,
                responder: Arc::new(Mutex::new(Some(tx))),
            },
            rx,
        )
    }

    #[test]
    fn pairing_replaced_request_cannot_be_accepted() {
        let store = BluezPinAgentStore::default();
        let (old, mut old_rx) = request();
        let (new, mut new_rx) = request();
        store.store(old.clone());
        assert!(store.get_pending().unwrap().same_request(&old));
        store.store(new.clone());
        assert!(!store.resolve_if_current(&old, true));
        assert!(matches!(old_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(matches!(new_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(store.resolve_if_current(&new, true));
        assert_eq!(new_rx.try_recv(), Ok(true));
        assert!(!store.resolve_if_current(&new, true));
    }

    #[test]
    fn pairing_cancelled_or_closed_request_cannot_be_accepted() {
        let store = BluezPinAgentStore::default();
        let (old, mut rx) = request();
        store.store(old.clone());
        assert!(store.resolve_if_current(&old, false));
        assert_eq!(rx.try_recv(), Ok(false));
        assert!(!store.resolve_if_current(&old, true));
        let (closed, rx) = request();
        drop(rx);
        store.store(closed.clone());
        assert!(store.get_pending().is_none());
        assert!(!store.resolve_if_current(&closed, true));
    }

    #[test]
    fn just_works_repair_window_is_bounded_and_peer_specific() {
        let window = JustWorksRepairWindow::default();
        assert!(!window.allows("AA:BB:CC:DD:EE:FF"));
        window.open("AA:BB:CC:DD:EE:FF", Duration::from_secs(120));
        assert!(window.allows("aa:bb:cc:dd:ee:ff"));
        assert!(!window.allows("11:22:33:44:55:66"));
        window.close();
        assert!(!window.allows("aa:bb:cc:dd:ee:ff"));
    }

    #[test]
    fn just_works_gate_rejects_unapproved_peers() {
        let store = BluezPinAgentStore::default();
        let window = JustWorksRepairWindow::default();
        window.open("AA:BB:CC:DD:EE:FF", Duration::from_secs(60));
        store.set_just_works_gate(window.gate());
        assert!(store.just_works_allowed("hci0", "AA:BB:CC:DD:EE:FF"));
        assert!(!store.just_works_allowed("hci0", "11:22:33:44:55:66"));
    }

    #[test]
    fn default_just_works_gate_denies_unbounded_requests() {
        let store = BluezPinAgentStore::default();
        assert!(!store.just_works_allowed("hci0", "AA:BB:CC:DD:EE:FF"));
    }

    #[test]
    fn request_authorization_rejects_with_bluez_rejected_error() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (agent, store) = BluezPinAgent::new(|| {});
        let err = agent
            .request_authorization("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF")
            .unwrap_err();
        assert_eq!(err.errorname(), "org.bluez.Error.Rejected");
        assert!(!store.just_works_allowed("hci0", "AA:BB:CC:DD:EE:FF"));
    }

    #[test]
    fn request_authorization_allows_only_bounded_repair_window() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (agent, store) = BluezPinAgent::new(|| {});
        let window = JustWorksRepairWindow::default();
        window.open("AA:BB:CC:DD:EE:FF", Duration::from_secs(60));
        store.set_just_works_gate(window.gate());

        assert!(agent
            .request_authorization("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF")
            .is_ok());
        let err = agent
            .request_authorization("/org/bluez/hci0/dev_11_22_33_44_55_66")
            .unwrap_err();
        assert_eq!(err.errorname(), "org.bluez.Error.Rejected");
    }

    #[test]
    fn pairing_failures_record_only_bluez_metrics_including_legacy_pin() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (agent, _store) = BluezPinAgent::new(|| {});
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();

        let err = agent
            .request_authorization("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF")
            .unwrap_err();
        assert_eq!(err.errorname(), "org.bluez.Error.Rejected");
        let legacy = agent
            .request_pin_code("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF")
            .unwrap_err();
        assert_eq!(legacy.errorname(), "org.freedesktop.DBus.Error.Failed");

        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(bluez.pairing_attempts, bluez_before.pairing_attempts + 2);
        assert_eq!(bluez.pairing_failures, bluez_before.pairing_failures + 2);
        assert_eq!(bluez.pairing_successes, bluez_before.pairing_successes);
        assert_eq!(bluez.pairing_latency_ms.count, bluez_before.pairing_latency_ms.count + 2);
        assert_eq!(kernel, kernel_before);
    }
}
