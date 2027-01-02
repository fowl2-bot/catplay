use std::{
    collections::BTreeSet,
    fs, io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use catplay_carplay::carplay_rx::{
    AirPlayReceiverHandleRef, AirPlayReceiverProfile, AirPlayReceiverSink,
    sink::{AirPlayEndpoint, AirPlayServer, AirPlayServerShared, PhoneAdvertisement},
};
use catplay_carplay::phone_priority::{PhonePriorityStore, ordered_candidates};
use catplay_hap::HomekitStorageRef;
use catplay_iap2_bt::{BluetoothError, BluetoothManager};
use catplay_mfi::MfiDeficeRef;
use catplay_util::{
    AbortOnDropHandle, ArcBox, AsyncShutdown, EventSleeper, Reconcilable, Reconciler, deadline_after, event_select, sleep, spawn,
};
use log::{debug, error, info, trace, warn};
use macaddr::MacAddr6;

use crate::{CarPlayServerSession, CarPlaySessionIdentity};

/// Removes `peer` from the last-connect cache and the priority list. Both are
/// always attempted; a missing file is not a failure. If both fail, the cache
/// error is returned and the priority list error is logged.
#[cfg(target_os = "linux")]
fn remove_peer_records(cache: Option<&std::path::Path>, store: &PhonePriorityStore, peer: MacAddr6) -> Result<(), CarPlayWirelessGadgetError> {
    let cache_result = cache.map_or(Ok(()), |file| {
        let result = fs::read_to_string(file).and_then(|current| {
            if current.trim().parse() == Ok(peer) {
                fs::remove_file(file)
            } else {
                Ok(())
            }
        });
        match result {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    });
    let priority_result = match store.forget(peer) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    };
    match (cache_result, priority_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(err)) => Err(CarPlayWirelessGadgetError::PhonePriority(ArcBox::new(err))),
        (Err(cache_err), priority_result) => {
            if let Err(err) = priority_result {
                warn!("Failed to remove iPhone peer {peer} from the priority list: {err}");
            }
            Err(CarPlayWirelessGadgetError::LastConnectCache(ArcBox::new(cache_err)))
        }
    }
}

/// Outcome of the current peer-specific Bluetooth paging task.
/// Neither an expired paging window nor successful paging establishes
/// whether the phone is offline or CarPlay projection is connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BluetoothPageOutcome {
    Attempting,
    RetryWindowElapsed,
    PageSucceeded,
    Cancelled,
}

struct BluetoothPageAttempt {
    // Dropping the owning handle aborts this task. No previous attempt's
    // outcome can leak into a replacement task or a different peer.
    _task: AbortOnDropHandle<()>,
    // The candidate currently being paged and its outcome.
    status: Arc<Mutex<(MacAddr6, BluetoothPageOutcome)>>,
}

impl BluetoothPageAttempt {
    fn outcome_for(&self, peer: MacAddr6) -> Option<BluetoothPageOutcome> {
        let (current, outcome) = *self.status.lock().ok()?;
        (current == peer).then_some(outcome)
    }
}

/// CarPlay HeadUnit (Wireless)
pub struct CarPlayWirelessGadget<T: AirPlayReceiverSink> {
    // AirPlay server
    server: Option<AirPlayServer>,
    endpoint: AirPlayEndpoint,
    // Bluetooth manager
    bluetooth: Option<BluetoothManager>,
    last_bt_peer: Option<MacAddr6>,
    last_bt_peer_task: Option<BluetoothPageAttempt>,
    name: String,

    hci: String,
    iface: String,
    ssid: String,
    pass: Option<String>,
    channel: Option<u8>,
    wpa: bool,

    // AirPlay shared state
    shared: AirPlayServerShared,

    // Dependencies
    homekit: HomekitStorageRef,
    mfi: Option<MfiDeficeRef>,

    // AirPlay sink
    sink: Arc<dyn Fn() -> T + Send + Sync + 'static>,

    invites_blocked: bool,
    // Set by a deliberate disconnect or forget; independent of car admission.
    user_disconnected: bool,
    // Last peer written to the priority list, to record each connection once.
    recorded_peer: Option<MacAddr6>,
    admission: Arc<dyn Fn() -> bool + Send + Sync>,
    last_mac: Option<MacAddr6>,
    #[cfg(windows)]
    last_bound_snapshot: Option<BoundSnapshot>,
    allowed_peer: Option<MacAddr6>,
    selection: Option<PhoneSelection>,
    #[cfg(target_os = "linux")]
    just_works_repair_window: catplay_bt::JustWorksRepairWindow,

    // BT "last-connect" cache file
    bt_last_connect_cache_file: Option<String>,
    bt_last_connect_cache_loaded: bool,

    last_multicast_check: Option<Instant>,
    poll_delay: Duration,
}

impl<T: AirPlayReceiverSink> CarPlayWirelessGadget<T> {
    pub fn new(
        homekit: HomekitStorageRef,
        mfi: Option<MfiDeficeRef>,
        shared: AirPlayServerShared,
        name: &str,

        hci: &str,
        iface: &str,
        ssid: &str,
        pass: Option<&str>,
        wpa: bool,
        channel: Option<u8>,

        bt_last_connect_cache_file: Option<&str>,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> Reconciler<Self> {
        Self::new_with_endpoint(
            homekit, mfi, shared, name, hci, iface, ssid, pass, wpa, channel,
            bt_last_connect_cache_file, AirPlayEndpoint::default(), sink,
        )
    }

    /// Endpoint is immutable for this gadget's lifetime. Its port is also
    /// used for interface drift detection; the default constructor is unchanged.
    pub fn new_with_endpoint(
        homekit: HomekitStorageRef,
        mfi: Option<MfiDeficeRef>,
        shared: AirPlayServerShared,
        name: &str,
        hci: &str,
        iface: &str,
        ssid: &str,
        pass: Option<&str>,
        wpa: bool,
        channel: Option<u8>,
        bt_last_connect_cache_file: Option<&str>,
        endpoint: AirPlayEndpoint,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> Reconciler<Self> {
        Reconciler::new(
            Self {
                last_bt_peer: None,
                last_bt_peer_task: None,
                name: name.into(),
                server: None,
                endpoint,
                bluetooth: None,

                hci: hci.into(),
                iface: iface.into(),
                ssid: ssid.into(),
                pass: pass.map(|p| p.into()),
                wpa,
                channel,

                homekit,
                mfi,
                shared,
                sink: Arc::new(sink),
                invites_blocked: false,
                user_disconnected: false,
                recorded_peer: None,
                admission: Arc::new(|| true),
                last_mac: None,
                #[cfg(windows)]
                last_bound_snapshot: None,
                allowed_peer: None,
                selection: None,
                #[cfg(target_os = "linux")]
                just_works_repair_window: catplay_bt::JustWorksRepairWindow::default(),
                bt_last_connect_cache_file: bt_last_connect_cache_file.map(|p| p.into()),
                bt_last_connect_cache_loaded: false,
                last_multicast_check: None,
                poll_delay: Duration::from_millis(50),
            },
            Ok(LocalState::Initial),
        )
    }
}

#[derive(thiserror::Error, Clone, PartialEq, Debug)]
pub enum CarPlayWirelessGadgetError {
    #[error("AirPlayServer: {0}")]
    AirPlayServer(ArcBox<io::Error>),
    #[error("Bonjour: {0}")]
    Bonjour(ArcBox<io::Error>),
    #[error("Bluetooth: {0}")]
    Bluetooth(ArcBox<BluetoothError>),

    #[error("Phone priority list: {0}")]
    PhonePriority(ArcBox<io::Error>),

    #[error("Bluetooth last-connect cache: {0}")]
    LastConnectCache(ArcBox<io::Error>),

    #[error("MacAddressChanged: {prev} vs {current}")]
    MacAddressChanged { prev: MacAddr6, current: MacAddr6 },
    #[error("InterfaceGone: I/O error: {0}")]
    InterfaceGone(ArcBox<io::Error>),
    #[error("Interface link is not RUNNING: {iface}")]
    InterfaceNotRunning { iface: String },
    #[error("IPv6 multicast readiness was lost: {iface}: {reason}")]
    MulticastLost { iface: String, reason: String },
    #[cfg(any(windows, test))]
    #[error("Bound listener set changed on {iface}: {prev:?} -> {current:?}")]
    BoundSetChanged {
        iface: String,
        prev: BoundSnapshot,
        current: BoundSnapshot,
    },
    #[error("Unexpected state")]
    UnexpectedState,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum CarPlayWirelessGadgetState {
    Initial,
    WaitingForBluetooth { hci: String },
    StartingBluetoothPower { hci: String, mac: MacAddr6 },
    StartingBluetooth { hci: String, mac: MacAddr6 },
    StartingLastConnect { hci: String, mac: MacAddr6, peer_mac: MacAddr6 },

    WaitingForInterface { iface: String },
    WaitingForInterfaceRunning { iface: String, mac: MacAddr6 },
    WaitingForStableMulticast { iface: String, mac: MacAddr6 },
    StartingServer { iface: String, mac: MacAddr6 },

    Inviting,
    Receiving,
    Passive,
}

// Status evaluation separated from syscalls for hardware-free fixtures.
fn check_network_health(iface: &str, running: io::Result<bool>, multicast: io::Result<()>) -> Result<(), CarPlayWirelessGadgetError> {
    let is_running = running.map_err(|_| CarPlayWirelessGadgetError::InterfaceNotRunning { iface: iface.into() })?;
    if !is_running {
        return Err(CarPlayWirelessGadgetError::InterfaceNotRunning { iface: iface.into() });
    }
    multicast.map_err(|err| CarPlayWirelessGadgetError::MulticastLost {
        iface: iface.into(),
        reason: err.to_string(),
    })
}

/// Exact adapter identity plus the scoped bound-set snapshot of the running
/// AirPlay listener. Addresses are a set: enumeration order is never part of
/// the identity, and duplicates cannot mask a renumbering.
#[cfg(any(windows, test))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct BoundSnapshot {
    pub adapter_id: String,
    pub addresses: BTreeSet<SocketAddr>,
}

#[cfg(any(windows, test))]
impl BoundSnapshot {
    /// Fresh probe of the adapter identity and advertisable scoped addresses.
    /// Fails closed on vanished, ambiguous, or otherwise unresolvable adapters.
    #[cfg(windows)]
    fn probe(iface: &str, port: u16) -> io::Result<Self> {
        Ok(Self {
            adapter_id: catplay_netif::adapter_id(iface)?,
            addresses: catplay_netif::local_addresses(iface, port)?
                .into_iter()
                .collect(),
        })
    }
}

// Link, IPv6 multicast, and MAC health all stay green across a same-MAC/index
// IPv4 renumbering, so only a drift between the exact bound snapshot and a
// fresh probe exposes it. Probe errors fail closed.
#[cfg(any(windows, test))]
fn bound_snapshot_health(iface: &str, prev: &BoundSnapshot, probe: io::Result<BoundSnapshot>) -> Result<(), CarPlayWirelessGadgetError> {
    let current = probe.map_err(|err| {
        CarPlayWirelessGadgetError::InterfaceGone(io::Error::new(err.kind(), format!("bound-set probe failed on {iface}: {err}")).into())
    })?;
    if prev == &current {
        return Ok(());
    }
    Err(CarPlayWirelessGadgetError::BoundSetChanged {
        iface: iface.into(),
        prev: prev.clone(),
        current,
    })
}

// While the radio is absent, frequent polling allocates a new D-Bus
// connection per attempt. Use slower retries for waits, rapid ticks only
// for local state transitions.
fn poll_interval(status: &Result<CarPlayWirelessGadgetState, CarPlayWirelessGadgetError>) -> Duration {
    match status {
        Err(_)
        | Ok(CarPlayWirelessGadgetState::WaitingForBluetooth { .. })
        | Ok(CarPlayWirelessGadgetState::StartingBluetoothPower { .. }) => Duration::from_millis(500),
        Ok(CarPlayWirelessGadgetState::WaitingForInterface { .. })
        | Ok(CarPlayWirelessGadgetState::WaitingForInterfaceRunning { .. })
        | Ok(CarPlayWirelessGadgetState::WaitingForStableMulticast { .. }) => Duration::from_millis(250),
        Ok(CarPlayWirelessGadgetState::Inviting | CarPlayWirelessGadgetState::Receiving | CarPlayWirelessGadgetState::Passive) => {
            Duration::from_millis(500)
        }
        Ok(_) => Duration::from_millis(50),
    }
}

/// A one-time move to one phone. Held in memory only: the configured
/// priority list is never rewritten for it, so a restart forgets it.
struct PhoneSelection {
    peer: MacAddr6,
    /// The session that was running when the selection was made. It does
    /// not count as the selected phone's session.
    before: Option<std::sync::Weak<dyn catplay_carplay::carplay_rx::AirPlayReceiverHandle>>,
}

/// Whether the selected phone is the one projecting: a session that started
/// after the selection, with the selected phone as the Bluetooth link. A
/// Bluetooth link alone is not enough, and neither is a session alone.
fn selection_confirmed<H: ?Sized>(
    peer: MacAddr6,
    before: Option<&std::sync::Weak<H>>,
    session: Option<&Arc<H>>,
    bt_link: Option<MacAddr6>,
) -> bool {
    let Some(session) = session else {
        return false;
    };
    let fresh = before.is_none_or(|before| !std::ptr::addr_eq(before.as_ptr(), Arc::as_ptr(session)));
    fresh && bt_link == Some(peer)
}

/// Phones to page, in order. A pin pages only `peer`; a one-time selection
/// pages only the selected phone; otherwise the priority list comes first.
fn paging_candidates(
    pinned: bool,
    selected: Option<MacAddr6>,
    priority: &[MacAddr6],
    peer: MacAddr6,
    last: Option<MacAddr6>,
) -> Vec<MacAddr6> {
    match (pinned, selected) {
        (true, _) => vec![peer],
        (false, Some(selected)) => vec![selected],
        (false, None) => ordered_candidates(priority, [Some(peer), last]),
    }
}

fn cached_peer_to_page(invites_blocked: bool, last_bt_peer: Option<MacAddr6>) -> Option<MacAddr6> {
    if invites_blocked { None } else { last_bt_peer }
}

fn idle_invite_state(invites_blocked: bool) -> LocalState {
    if invites_blocked {
        LocalState::Passive
    } else {
        LocalState::Inviting
    }
}

fn reconnect_peer_on_session_end(
    is_receiving: bool,
    invites_blocked: bool,
    has_active_session: bool,
    peer: Option<MacAddr6>,
) -> Option<MacAddr6> {
    if is_receiving && !has_active_session {
        cached_peer_to_page(invites_blocked, peer)
    } else {
        None
    }
}

type LocalResult<T> = Result<T, LocalError>;
type LocalStatus = LocalResult<LocalState>;
type LocalError = CarPlayWirelessGadgetError;
type LocalState = CarPlayWirelessGadgetState;

impl<T> From<LocalError> for LocalResult<T> {
    fn from(value: LocalError) -> Self {
        Err(value)
    }
}

impl From<LocalState> for LocalStatus {
    fn from(value: LocalState) -> Self {
        Ok(value)
    }
}

impl<T: AirPlayReceiverSink> CarPlayWirelessGadget<T> {
    const RESTART_DELAY: Duration = Duration::from_millis(1000);
    const MULTICAST_HEALTH_INTERVAL: Duration = Duration::from_secs(5);

    pub fn get_bt_last_connect(&mut self) -> Option<MacAddr6> {
        if let Some(bt) = self.bluetooth.as_mut() {
            return bt.get_last_connected();
        }
        None
    }

    pub fn set_bt_last_connect_cache_file(&mut self, file: impl Into<String>) {
        self.bt_last_connect_cache_file.replace(file.into());
        self.bt_last_connect_cache_loaded = false;
    }

    fn load_bt_last_connect(&mut self) {
        if self.bt_last_connect_cache_loaded {
            return;
        }

        let Some(file) = self.bt_last_connect_cache_file.as_ref() else {
            return;
        };

        self.bt_last_connect_cache_loaded = true;

        let Ok(current) = fs::read_to_string(file) else {
            return;
        };

        match current.trim().parse::<MacAddr6>() {
            Ok(mac) => {
                self.last_bt_peer.replace(mac);
            }
            Err(err) => {
                warn!("Failed to parse Bluetooth last-connect cache file {file}: {err:?}");
            }
        }
    }

    fn sync_bt_last_connect(&mut self) {
        let last_connect = self.get_bt_last_connect();
        if self.allowed_peer.is_none() && last_connect != self.recorded_peer {
            self.recorded_peer = last_connect;
            if let Some(peer) = last_connect {
                match PhonePriorityStore::default().record(peer) {
                    Ok(true) => info!("Added iPhone peer {peer} to phone priority list"),
                    Ok(false) => {}
                    Err(err) => warn!("Failed to record iPhone peer {peer} in phone priority list: {err}"),
                }
            }
        }
        if let Some(file) = self.bt_last_connect_cache_file.as_ref() {
            let Some(last_connect) = last_connect else {
                return;
            };

            let mac = last_connect.to_string();
            if fs::read_to_string(file).is_ok_and(|current| current.trim() == mac) {
                return;
            }

            let content = format!("{mac}\n");
            if let Err(err) = fs::write(file, content) {
                warn!("Failed to sync Bluetooth last-connect cache file {file}: {err:?}");
            }
        }
    }

    fn find_active_session(&mut self) -> Option<AirPlayReceiverHandleRef> {
        if let Some(session) = self.shared.borrow()
            && self.iface == session.iface()
        {
            return Some(session);
        }

        None
    }

    /// Routing hint that steers the wireless invitation to one pinned phone. It is not admission.
    ///
    /// Set before reconcile. A pin set after the gadget starts takes effect on the next
    /// reconcile tick for the Wi-Fi invite. On Windows, a pin set after the Bluetooth manager
    /// is created is not pushed into that running manager.
    ///
    /// Windows: the Bluetooth manager also filters connections to the pinned MAC.
    /// Linux: Bluetooth has no peer filter and does not page the pinned phone. This setter
    /// clears the cached paging targets (`last_bt_peer` and the last-connect cache file), but
    /// the Bluetooth manager's last-connected peer is not pin-aware, so a Linux receiver may
    /// still page a different phone. AirPlay admission is a boolean closure and is not
    /// peer-aware on either platform, so the pin does not limit which phone may open a session.
    pub fn set_allowed_peer(&mut self, peer: MacAddr6) {
        self.allowed_peer = Some(peer);
        // Never load a hotspot peer from a previous session.
        self.bt_last_connect_cache_file = None;
        self.last_bt_peer = None;
    }

    /// Current unauthenticated advertisement evidence for a caller-supplied
    /// peer. This does not select or grant admission to that peer.
    pub fn phone_advertisement(&self, peer: MacAddr6) -> PhoneAdvertisement {
        self.server.as_ref().map_or(PhoneAdvertisement::ObserverUnavailable, |server| server.phone_advertisement(peer))
    }

    /// Snapshot of the current paging attempt for this exact peer, if any.
    /// Cancellation, teardown and a new attempt discard the previous sample.
    pub fn bluetooth_page_outcome(&self, peer: MacAddr6) -> Option<BluetoothPageOutcome> {
        if self.paging_suppressed() || !(self.admission)() {
            return None;
        }
        self.last_bt_peer_task.as_ref()?.outcome_for(peer)
    }

    fn paging_suppressed(&self) -> bool {
        self.invites_blocked || self.user_disconnected
    }

    /// Bluetooth adapter this receiver pages on.
    pub fn bluetooth_adapter(&self) -> &str {
        &self.hci
    }

    /// The phone that last opened the Bluetooth link. The record outlives the
    /// link, so on its own it does not say the phone is still here: confirm it
    /// with [`Self::has_session`] or the adapter's link state.
    pub fn last_linked_phone(&mut self) -> Option<MacAddr6> {
        self.get_bt_last_connect()
    }

    /// Whether an AirPlay session is running on this receiver.
    pub fn has_session(&mut self) -> bool {
        self.find_active_session().is_some()
    }

    /// Pages and invites only `peer` until [`Self::clear_phone_selection`]. The
    /// priority list on disk is not touched. A pinned peer still wins.
    pub fn select_phone_once(&mut self, peer: MacAddr6) {
        let before = self.find_active_session().map(|session| Arc::downgrade(&session));
        self.selection = Some(PhoneSelection { peer, before });
        // Restart paging so the selected phone is paged next.
        self.last_bt_peer_task.take();
    }

    /// Back to the configured order.
    pub fn clear_phone_selection(&mut self) {
        if self.selection.take().is_some() {
            self.last_bt_peer_task.take();
        }
    }

    pub fn selected_phone(&self) -> Option<MacAddr6> {
        self.selection.as_ref().map(|sel| sel.peer)
    }

    /// True once the selected phone has a new session and the Bluetooth link.
    pub fn selected_phone_projecting(&mut self) -> bool {
        let Some((peer, before)) = self.selection.as_ref().map(|sel| (sel.peer, sel.before.clone())) else {
            return false;
        };
        let session = self.find_active_session();
        let link = self.get_bt_last_connect();
        selection_confirmed(peer, before.as_ref(), session.as_ref(), link)
    }

    /// Whether a deliberate disconnect or forget is holding paging and invites off.
    pub fn is_user_disconnected(&self) -> bool {
        self.user_disconnected
    }

    /// Whether the Bluetooth manager exists, so that a forget can reach the
    /// active Bluetooth backend.
    pub fn is_bluetooth_started(&self) -> bool {
        self.bluetooth.is_some()
    }

    /// Lifts a deliberate disconnect. The next reconcile pages and invites again.
    pub fn resume_phone_connections(&mut self) {
        self.user_disconnected = false;
    }

    /// Linux only. Deliberately disconnects the active phone: stops paging and
    /// invites, ends the AirPlay session and drops the Bluetooth link. Held until
    /// [`Self::resume_phone_connections`] or until this gadget is recreated.
    #[cfg(target_os = "linux")]
    pub async fn disconnect_phone(&mut self) -> io::Result<()> {
        let peer = self.get_bt_last_connect().or(self.last_bt_peer);
        self.disconnect_phone_peer(peer).await
    }

    /// Linux only. As [`Self::disconnect_phone`], but drops the link to `peer`
    /// only, the phone the caller confirmed. With `None` no link is touched;
    /// paging and invites are still held and the session ended.
    #[cfg(target_os = "linux")]
    pub async fn disconnect_phone_peer(&mut self, peer: Option<MacAddr6>) -> io::Result<()> {
        self.user_disconnected = true;
        self.last_bt_peer_task.take();
        // Closing the listener cancels its sessions; `render` starts a new one.
        if let Some(mut server) = self.server.take() {
            server.shutdown().await;
        }
        match peer {
            Some(peer) => catplay_bt::disconnect_peer(&self.hci, peer).await,
            None => Ok(()),
        }
    }

    /// Linux only. Removes one phone from its Bluetooth backend, then the
    /// priority list and reconnect caches. Local records are only removed after
    /// the backend forget succeeds. No re-pair window is opened. If it is the
    /// active phone, it is disconnected first and connections stay held as for
    /// `disconnect_phone`.
    #[cfg(target_os = "linux")]
    pub async fn forget_phone(&mut self, peer: MacAddr6) -> Result<(), CarPlayWirelessGadgetError> {
        if self.get_bt_last_connect().or(self.last_bt_peer) == Some(peer)
            && let Err(err) = self.disconnect_phone().await
        {
            // Bond removal below also drops the link.
            warn!("Failed to disconnect iPhone peer {peer}: {err}");
        }
        if let Some(bt) = self.bluetooth.as_ref()
            && let Err(err) = bt.forget_device(peer).await
        {
            return Err(LocalError::Bluetooth(ArcBox::new(err)));
        }
        self.last_bt_peer_task.take();
        let mut first_error = None;
        if let Err(err) = self.drop_remembered_peer(peer) {
            first_error = Some(err);
        }
        first_error.map_or(Ok(()), Err)
    }

    #[cfg(target_os = "linux")]
    fn drop_remembered_peer(&mut self, peer: MacAddr6) -> Result<(), CarPlayWirelessGadgetError> {
        if self.selected_phone() == Some(peer) {
            self.selection = None;
        }
        if let Some(bt) = self.bluetooth.as_mut() {
            bt.forget_last_connected(peer);
        }
        self.recorded_peer = None;
        if self.last_bt_peer == Some(peer) {
            self.last_bt_peer = None;
        }
        remove_peer_records(
            self.bt_last_connect_cache_file.as_ref().map(AsRef::as_ref),
            &PhonePriorityStore::default(),
            peer,
        )
    }

    pub fn set_connection_admission(&mut self, admission: impl Fn() -> bool + Send + Sync + 'static) {
        self.admission = Arc::new(admission);
    }

    pub fn set_invites_blocked(&mut self, blocked: bool) {
        self.invites_blocked = blocked;
        if blocked {
            self.last_bt_peer_task.take();
            if let Some(server) = self.server.as_mut() {
                server.stop_inviting();
            }
        }
    }

    /// Linux BlueZ only. Opens a bounded, peer-specific Just Works re-pair window. Standard
    /// Just Works authorization remains denied outside this window, and numeric
    /// comparison still requires explicit user resolution.
    #[cfg(target_os = "linux")]
    pub fn open_just_works_repair_window(&self, peer: MacAddr6, duration: Duration) {
        self.just_works_repair_window.open(&peer.to_string(), duration);
    }

    /// Explicitly forgets the authorized peer and removes stale BlueZ bond state.
    /// This is bounded to the known peer identity and never touches unrelated devices.
    /// A bounded Just Works re-pair window is opened for the same peer so recovery
    /// can complete without unconditional trust.
    #[cfg(target_os = "linux")]
    pub async fn forget_authorized_peer(&mut self) -> Result<(), CarPlayWirelessGadgetError> {
        self.last_bt_peer_task.take();
        let peer = self.get_bt_last_connect().or(self.last_bt_peer);
        self.last_bt_peer = None;
        if let Some(file) = self.bt_last_connect_cache_file.as_ref() {
            match fs::remove_file(file) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => warn!("Failed to remove Bluetooth last-connect cache {file}: {err:?}"),
            }
        }
        let Some(peer) = peer else {
            return Ok(());
        };
        if let Err(err) = self.drop_remembered_peer(peer) {
            warn!("Failed to remove iPhone peer {peer} from remembered phones: {err}");
        }
        // Allow only this known peer to complete a bounded standard Just Works
        // re-pair after explicit forget/recovery. Numeric comparison remains
        // explicit and is never auto-confirmed.
        self.open_just_works_repair_window(peer, Duration::from_secs(120));
        let Some(bt) = self.bluetooth.as_ref() else {
            return Ok(());
        };
        match bt.remove_bluez_device(peer).await {
            Ok(()) => {
                info!("Removed stale BlueZ bond for authorized peer {peer}");
                Ok(())
            }
            Err(err) => {
                warn!("Failed to remove stale BlueZ bond for authorized peer {peer}: {err:?}");
                Err(LocalError::Bluetooth(ArcBox::new(err)))
            }
        }
    }
}

impl<T: AirPlayReceiverSink> AsyncShutdown for CarPlayWirelessGadget<T> {
    async fn shutdown(&mut self) {
        self.last_bt_peer_task.take();
        if let Some(mut bluetooth) = self.bluetooth.take() {
            bluetooth.shutdown().await;
        }
        self.server.take().shutdown().await;
    }
}

impl<T: AirPlayReceiverSink> EventSleeper for CarPlayWirelessGadget<T> {
    async fn sleep(&mut self) -> Option<catplay_util::EventToken> {
        event_select!(deadline_after(self.poll_delay))
    }
}

impl<T: AirPlayReceiverSink> Reconcilable for CarPlayWirelessGadget<T> {
    type Output = LocalStatus;

    async fn on_update(&mut self, new: LocalStatus) -> LocalStatus {
        match new {
            Ok(ref ok) => info!("Progressing -> {ok:?}"),
            Err(ref err) => error!("Entered error state: {err:?}"),
        };

        if new.is_err() {
            debug!("Cleaning up due to error state");
            self.last_bt_peer_task.take();
            if let Some(mut bluetooth) = self.bluetooth.take() {
                bluetooth.shutdown().await;
            }
            if let Some(mut server) = self.server.take() {
                server.shutdown().await;
            }
            self.last_multicast_check = None;
            self.last_mac.take();
            #[cfg(windows)]
            {
                self.last_bound_snapshot = None;
            }
        }

        self.poll_delay = poll_interval(&new);

        new
    }

    async fn render(&mut self, prev: LocalStatus, update: Instant) -> LocalStatus {
        let Ok(_status) = prev.as_ref() else {
            let err = prev.err().unwrap();

            if update.elapsed() > Self::RESTART_DELAY {
                return LocalState::Initial.into();
            }

            return err.into();
        };

        if !(self.admission)() {
            self.set_invites_blocked(true);
            return LocalState::Passive.into();
        }
        self.load_bt_last_connect();
        self.sync_bt_last_connect();

        // BlueZ may exit without Profile1.Release. Recover the registered
        // iAP2 profile rather than leaving a stale advertisement/session.
        if self
            .bluetooth
            .as_ref()
            .is_some_and(|bt| !bt.is_iap2_registered())
        {
            return LocalError::Bluetooth(ArcBox::new(BluetoothError::ProfileLost)).into();
        }

        // A stable MAC is not sufficient: AP carrier and IPv6 multicast can
        // disappear without renumbering. Probe link on each steady tick and
        // multicast at a bounded interval.
        if self.server.is_some() {
            let should_probe_multicast = self
                .last_multicast_check
                .is_none_or(|last| last.elapsed() >= Self::MULTICAST_HEALTH_INTERVAL);
            let running = catplay_netif::is_iface_running(&self.iface);
            let multicast = if should_probe_multicast {
                catplay_netif::is_mdns_v6_stable(&self.iface)
            } else {
                Ok(())
            };
            check_network_health(&self.iface, running, multicast)?;
            if should_probe_multicast {
                self.last_multicast_check = Some(Instant::now());
            }

            // Bonjour registration can fail asynchronously (e.g. DNS-SD callback
            // error after pending start). Surface that as a recoverable error so
            // the reconciler restarts advertisement boundedly.
            if let Some(status) = self.server.as_ref().and_then(|s| s.advertisement_status()) {
                if status == catplay_bonjour::RegistrationStatus::Failed {
                    return Err(LocalError::Bonjour(ArcBox::new(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Bonjour advertisement registration failed asynchronously",
                    ))));
                }
            }
        }

        if let Some(last_mac) = self.last_mac {
            let mac = catplay_netif::find_mac_address(&self.iface);
            match mac {
                Ok(v) if v != last_mac => {
                    return Err(LocalError::MacAddressChanged {
                        prev: last_mac,
                        current: v,
                    });
                }
                Err(err) => {
                    return Err(LocalError::InterfaceGone(err.into()));
                }
                _ => {}
            }
        }

        // A same-MAC/index IPv4 renumbering keeps link, IPv6 multicast, and MAC
        // health green while the listener stays bound at dead addresses. Compare
        // the exact bound snapshot with a fresh probe and restart listener and
        // advertisement atomically on drift. An active session on this interface
        // is left alone; the drift is re-evaluated on a later tick once it ends.
        #[cfg(windows)]
        if self.server.is_some()
            && self.find_active_session().is_none()
            && let Some(prev) = self.last_bound_snapshot.clone()
        {
            let probe = BoundSnapshot::probe(&self.iface, self.endpoint.port());
            if let Err(err) = bound_snapshot_health(&self.iface, &prev, probe) {
                info!("Restarting AirPlay listener and advertisement after bound-set drift: {err}");
                if let Some(mut server) = self.server.take() {
                    server.shutdown().await;
                }
                self.last_bound_snapshot = None;
                self.last_multicast_check = None;
                if let Some(mac) = self.last_mac {
                    return LocalState::StartingServer {
                        iface: self.iface.clone(),
                        mac,
                    }
                    .into();
                }
                return LocalError::UnexpectedState.into();
            }
        }

        // A deliberate disconnect closed the listener; start a fresh one.
        if self.server.is_none()
            && matches!(
                _status,
                LocalState::Inviting | LocalState::Receiving | LocalState::Passive | LocalState::StartingLastConnect { .. }
            )
            && let Some(mac) = self.last_mac
        {
            return LocalState::StartingServer {
                iface: self.iface.clone(),
                mac,
            }
            .into();
        }

        match _status {
            LocalState::Initial => LocalState::WaitingForBluetooth { hci: self.hci.clone() }.into(),
            LocalState::WaitingForBluetooth { hci } => {
                let mac = match BluetoothManager::query_mac(hci).await {
                    Err(err) => {
                        trace!("BlueZ is down: {err:?}");
                        return LocalState::WaitingForBluetooth { hci: hci.into() }.into();
                    }
                    Ok(v) => v,
                };

                debug!("Discovered Bluetooth MAC: {mac}");
                LocalState::StartingBluetooth { hci: hci.clone(), mac }.into()
            }
            LocalState::StartingBluetooth { hci, mac } => {
                let mfi = self.mfi.clone();
                let identity = CarPlaySessionIdentity {
                    display_name: self.name.clone(),
                    ncm_iface: None,
                    bt_mac: Some(*mac),
                    wifi_ssid: Some(self.ssid.clone()),
                    wifi_passphrase: self.pass.clone(),
                    wifi_is_wpa: self.wpa,
                    wifi_channel: self.channel,
                    is_usb_transport: false,
                    wants_now_playing: false,
                    ..CarPlaySessionIdentity::default()
                };

                let cb = move || CarPlayServerSession::new(mfi.clone(), identity.clone()).0;
                let mut mgr = BluetoothManager::new(false, true, true, hci, cb);
                #[cfg(windows)]
                if let Some(peer) = self.allowed_peer {
                    mgr.set_allowed_peer(peer);
                }
                let admission = self.admission.clone();
                mgr.set_connection_admission(move || admission());
                mgr.start_with_alias(&self.name)
                    .await
                    .map_err(|e| LocalError::Bluetooth(e.into()))?;
                // Deny standard Just Works by default; only allow a bounded,
                // peer-specific re-pair window explicitly opened for recovery.
                #[cfg(target_os = "linux")]
                mgr.set_just_works_gate(self.just_works_repair_window.gate());

                self.bluetooth.replace(mgr);

                LocalState::StartingBluetoothPower {
                    hci: hci.into(),
                    mac: *mac,
                }
                .into()
            }
            LocalState::StartingBluetoothPower { hci, mac } => {
                // If possible, our app will be the first to set Powered = true;
                // this isn't strictly necessary, but reduces chances of a race where iOS caches SDP profiles without iAP2

                if let Err(err) = BluetoothManager::start_power(hci, &self.name).await {
                    debug!("Could not power-up Bluetooth: {err:?}");

                    // Repeated Powered = true attempts also automate unglitching process of some Realtek chips
                    return LocalState::StartingBluetoothPower {
                        hci: hci.into(),
                        mac: *mac,
                    }
                    .into();
                }

                LocalState::WaitingForInterface { iface: self.iface.clone() }.into()
            }
            LocalState::WaitingForInterface { iface } => {
                let mac = catplay_netif::find_mac_address(iface);
                match mac {
                    Ok(mac) => {
                        self.last_mac.replace(mac);
                        LocalState::WaitingForInterfaceRunning {
                            iface: iface.to_string(),
                            mac,
                        }
                    }
                    .into(),
                    Err(_) => LocalState::WaitingForInterface { iface: iface.to_string() }.into(),
                }
            }
            LocalState::WaitingForInterfaceRunning { iface, mac } => {
                let stable = catplay_netif::is_iface_running(iface);

                match stable {
                    Ok(true) => LocalState::WaitingForStableMulticast {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                    _ => LocalState::WaitingForInterfaceRunning {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                }
            }

            LocalState::WaitingForStableMulticast { iface, mac } => {
                if !matches!(catplay_netif::is_iface_running(iface), Ok(true)) {
                    return LocalState::WaitingForInterfaceRunning {
                        iface: iface.clone(),
                        mac: *mac,
                    }
                    .into();
                }
                let stable = catplay_netif::is_mdns_v6_stable(iface);

                match stable {
                    Ok(_) => LocalState::StartingServer {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                    Err(_) => LocalState::WaitingForStableMulticast {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                }
            }

            LocalState::StartingServer { iface, mac } => {
                let sink = self.sink.clone();
                let mut server = AirPlayServer::new_with_endpoint(
                    &self.endpoint,
                    *mac,
                    iface,
                    self.homekit.clone(),
                    self.mfi.clone(),
                    self.shared.clone(),
                    AirPlayReceiverProfile::CarPlay,
                    move || (sink)(),
                );

                self.last_mac.replace(*mac);
                server
                    .bind()
                    .await
                    .map_err(|err| LocalError::AirPlayServer(err.into()))?;
                server
                    .start_advertise()
                    .map_err(|err| LocalError::Bonjour(err.into()))?;
                // In pinned mode, observe even while proactive invitations
                // are disabled. The inviter shares this watcher.
                if self.allowed_peer.is_some() {
                    server.start_phone_observation();
                }
                // Track the exact adapter identity and scoped bound set the
                // listener was started with, so a later same-MAC renumbering is
                // detected against a fresh probe instead of passing unnoticed.
                #[cfg(windows)]
                match BoundSnapshot::probe(iface, self.endpoint.port()) {
                    Ok(snapshot) => self.last_bound_snapshot = Some(snapshot),
                    Err(err) => return LocalError::InterfaceGone(err.into()).into(),
                }
                self.server.replace(server);

                let preferred = match (self.allowed_peer, self.selected_phone()) {
                    (None, Some(selected)) => Some(selected),
                    (None, None) => PhonePriorityStore::default().load().ok().and_then(|list| list.first().copied()),
                    (Some(_), _) => None,
                };
                if let Some(peer_mac) = cached_peer_to_page(self.paging_suppressed(), preferred.or(self.last_bt_peer)) {
                    return LocalState::StartingLastConnect {
                        hci: self.hci.clone(),
                        mac: *mac,
                        peer_mac,
                    }
                    .into();
                }

                idle_invite_state(self.paging_suppressed()).into()
            }
            LocalState::StartingLastConnect { hci, peer_mac, .. } => {
                if self.paging_suppressed() {
                    self.last_bt_peer_task.take();
                    if let Some(server) = self.server.as_mut() {
                        server.stop_inviting();
                    }
                    return LocalState::Passive.into();
                }

                if self.last_bt_peer_task.is_none() {
                    let hci = hci.clone();
                    let peer_mac = *peer_mac;
                    let admission = self.admission.clone();
                    let Some(pager) = self
                        .bluetooth
                        .as_ref()
                        .and_then(BluetoothManager::iap2_pager)
                    else {
                        return LocalError::Bluetooth(ArcBox::new(BluetoothError::ProfileLost)).into();
                    };
                    let selected = self.selected_phone();
                    let priority = match (self.allowed_peer, selected) {
                        (None, None) => PhonePriorityStore::default().load().unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    let candidates = paging_candidates(self.allowed_peer.is_some(), selected, &priority, peer_mac, self.last_bt_peer);
                    let status = Arc::new(Mutex::new((candidates[0], BluetoothPageOutcome::Attempting)));
                    let task_status = status.clone();
                    let task = spawn(async move {
                        let report = |value| {
                            if let Ok(mut state) = task_status.lock() { state.1 = value; }
                        };
                        const PER_PHONE_TIMEOUT: Duration = Duration::from_secs(5);
                        const INVITE_DEADLINE: Duration = Duration::from_millis(60000);
                        const INVITE_RETRY: Duration = Duration::from_millis(100);
                        // After the first minute, keep paging at a lower duty cycle so a phone that
                        // arrives late (or turns Bluetooth on late) still gets reconnected. The task is
                        // dropped, and the paging stops, once a session is received.
                        const INVITE_RETRY_SLOW: Duration = Duration::from_millis(10000);

                        let invite_deadline = Instant::now() + INVITE_DEADLINE;
                        let mut last_err = None;
                        let mut slow = false;
                        let mut index = 0;
                        let mut phone_deadline = Instant::now() + PER_PHONE_TIMEOUT;
                        let rotate = |index: &mut usize| {
                            *index = (*index + 1) % candidates.len();
                            if let Ok(mut state) = task_status.lock() {
                                state.0 = candidates[*index];
                                if state.1 != BluetoothPageOutcome::RetryWindowElapsed {
                                    state.1 = BluetoothPageOutcome::Attempting;
                                }
                            }
                            info!("Trying iPhone peer {}", candidates[*index]);
                        };

                        loop {
                            if !admission() {
                                report(BluetoothPageOutcome::Cancelled);
                                return;
                            }
                            let gate = admission.clone();
                            let candidate = candidates[index];
                            let address = candidate.to_string();
                            let attempt = pager.connect(&hci, &address, move || gate());
                            // A single candidate keeps the pager's own timing.
                            let result = if candidates.len() > 1 {
                                tokio::time::timeout(PER_PHONE_TIMEOUT, attempt).await.ok()
                            } else {
                                Some(attempt.await)
                            };
                            match result {
                                Some(Ok(_)) => {
                                    if admission() {
                                        report(BluetoothPageOutcome::PageSucceeded);
                                        info!("Successful reconnect to iPhone peer {candidate}");
                                    } else {
                                        report(BluetoothPageOutcome::Cancelled);
                                    }
                                    return;
                                }
                                Some(Err(err)) => {
                                    last_err.replace(err);
                                }
                                None => debug!("Timed out paging iPhone peer {candidate}"),
                            }

                            if !admission() {
                                report(BluetoothPageOutcome::Cancelled);
                                return;
                            }
                            let remaining = invite_deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                if !slow {
                                    slow = true;
                                    report(BluetoothPageOutcome::RetryWindowElapsed);
                                    if let Some(err) = last_err.as_ref() {
                                        warn!(
                                            "Failed to reconnect to iPhone peer {candidate} before invite deadline: {err:?}; retrying every {INVITE_RETRY_SLOW:?}"
                                        );
                                    }
                                }
                                sleep(INVITE_RETRY_SLOW).await;
                                if candidates.len() > 1 {
                                    rotate(&mut index);
                                    phone_deadline = Instant::now() + PER_PHONE_TIMEOUT;
                                }
                                continue;
                            }

                            if candidates.len() > 1 && Instant::now() >= phone_deadline {
                                rotate(&mut index);
                                phone_deadline = Instant::now() + PER_PHONE_TIMEOUT;
                            }

                            sleep(remaining.min(INVITE_RETRY)).await;
                        }
                    });
                    self.last_bt_peer_task.replace(BluetoothPageAttempt { _task: task, status });
                }
                LocalState::Inviting.into()
            }
            LocalState::Inviting {} => {
                let invite_target = self.allowed_peer.or(self.selected_phone());
                if self.find_active_session().is_some() {
                    self.last_bt_peer_task.take();
                    return LocalState::Receiving.into();
                }

                let Some(server) = self.server.as_mut() else {
                    return LocalError::UnexpectedState.into();
                };

                if self.invites_blocked || self.user_disconnected {
                    self.last_bt_peer_task.take();
                    server.stop_inviting();
                    return LocalState::Passive.into();
                }

                server.start_inviting_to(invite_target);
                LocalState::Inviting.into()
            }
            LocalState::Receiving | LocalState::Passive => {
                let suppressed = self.paging_suppressed();
                let Some(server) = self.server.as_mut() else {
                    return LocalError::UnexpectedState.into();
                };

                if _status == &LocalState::Receiving || suppressed {
                    self.last_bt_peer_task.take(); // Stop last connect task now
                }

                server.stop_inviting();

                // The session just ended (e.g. the phone's Wi-Fi went away). The phone dropped its Bluetooth
                // link when the session started, so nothing brings it back unless we page it again.
                let has_active_session = self.find_active_session().is_some();
                if let Some(peer_mac) = reconnect_peer_on_session_end(
                    _status == &LocalState::Receiving,
                    suppressed,
                    has_active_session,
                    self.get_bt_last_connect().or(self.last_bt_peer),
                ) && let Some(mac) = self.last_mac
                {
                    info!("Session ended, reconnecting to iPhone peer {peer_mac}");
                    return LocalState::StartingLastConnect {
                        hci: self.hci.clone(),
                        mac,
                        peer_mac,
                    }
                    .into();
                }

                match has_active_session {
                    false if !suppressed => {
                        if let Some(mac) = self.last_mac
                            && let Some(peer_mac) =
                                cached_peer_to_page(suppressed, self.get_bt_last_connect().or(self.last_bt_peer))
                        {
                            LocalState::StartingLastConnect {
                                hci: self.hci.clone(),
                                mac,
                                peer_mac,
                            }
                            .into()
                        } else {
                            LocalState::Inviting.into()
                        }
                    }
                    false => LocalState::Passive.into(),
                    true => LocalState::Receiving.into(),
                }
            }
        }
    }
}

#[cfg(test)]
mod runtime_readiness_recovery_tests {
    use super::*;
    use std::io::ErrorKind;

    #[tokio::test]
    async fn paging_outcome_is_bound_to_peer_and_attempt_lifetime() {
        let a = MacAddr6::new(0, 1, 2, 3, 4, 5);
        let b = MacAddr6::new(0, 1, 2, 3, 4, 6);
        let status = Arc::new(Mutex::new((a, BluetoothPageOutcome::Attempting)));
        let attempt = BluetoothPageAttempt {
            _task: spawn(std::future::pending::<()>()),
            status: status.clone(),
        };
        assert_eq!(attempt.outcome_for(a), Some(BluetoothPageOutcome::Attempting));
        assert_eq!(attempt.outcome_for(b), None);
        status.lock().unwrap().1 = BluetoothPageOutcome::RetryWindowElapsed;
        assert_eq!(attempt.outcome_for(a), Some(BluetoothPageOutcome::RetryWindowElapsed));
        status.lock().unwrap().1 = BluetoothPageOutcome::PageSucceeded;
        assert_eq!(attempt.outcome_for(a), Some(BluetoothPageOutcome::PageSucceeded));
        // Rotating to the next candidate moves the outcome with it.
        status.lock().unwrap().0 = b;
        assert_eq!(attempt.outcome_for(a), None);
        assert_eq!(attempt.outcome_for(b), Some(BluetoothPageOutcome::PageSucceeded));
        drop(attempt);
        let replacement = BluetoothPageAttempt {
            _task: spawn(std::future::pending::<()>()),
            status: Arc::new(Mutex::new((a, BluetoothPageOutcome::Attempting))),
        };
        status.lock().unwrap().1 = BluetoothPageOutcome::Cancelled;
        assert_eq!(replacement.outcome_for(a), Some(BluetoothPageOutcome::Attempting));
    }

    #[test]
    fn slow_polling_when_bluez_missing_or_power_attempt_repeats() {
        let mac = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(
            poll_interval(&Ok(LocalState::WaitingForBluetooth { hci: "hci1".into() })),
            Duration::from_millis(500)
        );
        assert_eq!(
            poll_interval(&Ok(LocalState::StartingBluetoothPower { hci: "hci1".into(), mac })),
            Duration::from_millis(500)
        );
        assert_eq!(
            poll_interval(&Ok(LocalState::WaitingForInterface { iface: "wlan0".into() })),
            Duration::from_millis(250)
        );
        assert_eq!(poll_interval(&Ok(LocalState::Inviting)), Duration::from_millis(500));
        assert_eq!(
            poll_interval(&Ok(LocalState::StartingServer {
                iface: "wlan0".into(),
                mac
            })),
            Duration::from_millis(50)
        );
        assert_eq!(poll_interval(&Err(LocalError::UnexpectedState)), Duration::from_millis(500));
    }

    #[test]
    fn running_and_multicast_are_both_required() {
        assert!(check_network_health("wlan0", Ok(true), Ok(())).is_ok());
        assert!(matches!(
            check_network_health("wlan0", Ok(false), Ok(())),
            Err(CarPlayWirelessGadgetError::InterfaceNotRunning { .. })
        ));
        assert!(matches!(
            check_network_health("wlan0", Err(io::Error::from(ErrorKind::NotFound)), Ok(())),
            Err(CarPlayWirelessGadgetError::InterfaceNotRunning { .. })
        ));
        assert!(matches!(
            check_network_health("wlan0", Ok(true), Err(io::Error::from(ErrorKind::AddrNotAvailable))),
            Err(CarPlayWirelessGadgetError::MulticastLost { .. })
        ));
    }

    #[test]
    fn readiness_recovers_after_interface_and_multicast_return() {
        for result in [
            check_network_health("wlan0", Ok(false), Ok(())),
            check_network_health("wlan0", Ok(true), Err(io::Error::from(ErrorKind::AddrNotAvailable))),
        ] {
            assert!(result.is_err());
        }
        assert!(check_network_health("wlan0", Ok(true), Ok(())).is_ok());
    }

    #[test]
    fn cached_peer_is_not_paged_when_invites_blocked() {
        let peer = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(cached_peer_to_page(true, Some(peer)), None);
        assert_eq!(cached_peer_to_page(true, None), None);
    }

    #[test]
    fn cached_peer_pages_only_when_invites_allowed() {
        let peer = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(cached_peer_to_page(false, Some(peer)), Some(peer));
        assert_eq!(cached_peer_to_page(false, None), None);
    }

    #[test]
    fn idle_invite_state_reflects_car_readiness() {
        assert_eq!(idle_invite_state(true), LocalState::Passive);
        assert_eq!(idle_invite_state(false), LocalState::Inviting);
    }

    #[test]
    fn no_car_with_cached_peer_blocks_paging() {
        let peer = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(reconnect_peer_on_session_end(true, true, false, Some(peer)), None);
        assert_eq!(cached_peer_to_page(true, Some(peer)), None);
    }

    #[test]
    fn car_loss_during_session_blocks_reconnect_paging() {
        let peer = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(reconnect_peer_on_session_end(true, true, false, Some(peer)), None);
        assert_eq!(reconnect_peer_on_session_end(true, true, true, Some(peer)), None);
    }

    #[test]
    fn cancellation_and_reenable_controls_cached_peer_paging() {
        let peer = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(cached_peer_to_page(true, Some(peer)), None);
        assert_eq!(cached_peer_to_page(false, Some(peer)), Some(peer));
        assert_eq!(idle_invite_state(true), LocalState::Passive);
        assert_eq!(idle_invite_state(false), LocalState::Inviting);
        // Re-enable with no active session should page cached peer again.
        assert_eq!(reconnect_peer_on_session_end(false, false, false, Some(peer)), None);
        assert_eq!(cached_peer_to_page(false, Some(peer)), Some(peer));
    }

    #[test]
    fn normal_reconnect_pages_cached_peer_when_car_ready() {
        let peer = MacAddr6::new(0, 1, 2, 3, 4, 5);
        assert_eq!(reconnect_peer_on_session_end(true, false, false, Some(peer)), Some(peer));
        assert_eq!(reconnect_peer_on_session_end(false, false, false, Some(peer)), None);
        assert_eq!(reconnect_peer_on_session_end(true, false, true, Some(peer)), None);
    }
}

#[cfg(test)]
mod bound_set_recovery_tests {
    use super::*;

    fn snapshot(adapter_id: &str, addresses: &[SocketAddr]) -> BoundSnapshot {
        BoundSnapshot {
            adapter_id: adapter_id.into(),
            addresses: addresses.iter().copied().collect(),
        }
    }

    fn v4(ip: &str) -> SocketAddr {
        format!("{ip}:5000").parse().unwrap()
    }

    fn v6(ip: &str, scope: u32) -> SocketAddr {
        format!("[{ip}%{scope}]:5000").parse().unwrap()
    }

    fn bound_set() -> Vec<SocketAddr> {
        vec![v4("192.0.2.2"), v6("fe80::1", 12)]
    }

    #[test]
    fn unchanged_bound_set_is_stable_regardless_of_enumeration_order() {
        let prev = snapshot("{guid-a}", &bound_set());
        let mut reordered = bound_set();
        reordered.reverse();
        assert_eq!(bound_snapshot_health("wlan0", &prev, Ok(snapshot("{guid-a}", &reordered))), Ok(()));
    }

    #[test]
    fn same_mac_index_ipv4_renumber_is_detected() {
        let prev = snapshot("{guid-a}", &bound_set());
        let current = snapshot("{guid-a}", &[v4("192.0.2.9"), v6("fe80::1", 12)]);
        let err = bound_snapshot_health("wlan0", &prev, Ok(current.clone())).unwrap_err();
        assert_eq!(
            err,
            CarPlayWirelessGadgetError::BoundSetChanged {
                iface: "wlan0".into(),
                prev,
                current,
            }
        );
    }

    #[test]
    fn scoped_ipv6_identity_change_is_detected() {
        let prev = snapshot("{guid-a}", &bound_set());
        let current = snapshot("{guid-a}", &[v4("192.0.2.2"), v6("fe80::1", 13)]);
        assert!(matches!(
            bound_snapshot_health("wlan0", &prev, Ok(current)),
            Err(CarPlayWirelessGadgetError::BoundSetChanged { .. })
        ));
    }

    #[test]
    fn adapter_identity_change_with_equal_addresses_is_detected() {
        let prev = snapshot("{guid-a}", &bound_set());
        let current = snapshot("{guid-b}", &bound_set());
        assert!(matches!(
            bound_snapshot_health("wlan0", &prev, Ok(current)),
            Err(CarPlayWirelessGadgetError::BoundSetChanged { .. })
        ));
    }

    #[test]
    fn ambiguous_adapter_probe_fails_closed() {
        let prev = snapshot("{guid-a}", &bound_set());
        let probe: io::Result<BoundSnapshot> = Err(io::Error::new(io::ErrorKind::InvalidInput, "adapter \"Wi-Fi\" is ambiguous"));
        let err = bound_snapshot_health("wlan0", &prev, probe).unwrap_err();
        assert!(matches!(err, CarPlayWirelessGadgetError::InterfaceGone(_)));
        assert_eq!(
            err.to_string(),
            "InterfaceGone: I/O error: bound-set probe failed on wlan0: adapter \"Wi-Fi\" is ambiguous"
        );
    }

    #[test]
    fn vanished_adapter_probe_fails_closed() {
        let prev = snapshot("{guid-a}", &bound_set());
        let probe: io::Result<BoundSnapshot> = Err(io::Error::from(io::ErrorKind::NotFound));
        let err = bound_snapshot_health("wlan0", &prev, probe).unwrap_err();
        assert!(matches!(err, CarPlayWirelessGadgetError::InterfaceGone(_)));
    }
}

#[cfg(test)]
mod phone_selection_tests {
    use super::*;

    fn mac(last: u8) -> MacAddr6 {
        MacAddr6::new(0x02, 0x11, 0x22, 0x33, 0x44, last)
    }

    #[test]
    fn a_selection_pages_only_the_selected_phone_and_a_pin_still_wins() {
        let priority = [mac(1), mac(2)];
        assert_eq!(paging_candidates(false, None, &priority, mac(3), Some(mac(4))), vec![mac(1), mac(2), mac(3), mac(4)]);
        assert_eq!(paging_candidates(false, Some(mac(2)), &priority, mac(1), Some(mac(1))), vec![mac(2)]);
        assert_eq!(paging_candidates(true, Some(mac(2)), &priority, mac(5), None), vec![mac(5)]);
    }

    #[test]
    fn only_a_new_session_with_the_selected_link_confirms() {
        let old = Arc::new(());
        let before = Some(Arc::downgrade(&old));
        let new = Arc::new(());
        // Bluetooth link alone.
        assert!(!selection_confirmed(mac(2), before.as_ref(), None, Some(mac(2))));
        // The session from before the selection, even with the right link.
        assert!(!selection_confirmed(mac(2), before.as_ref(), Some(&old), Some(mac(2))));
        // A new session, but another phone holds the link or none does.
        assert!(!selection_confirmed(mac(2), before.as_ref(), Some(&new), Some(mac(1))));
        assert!(!selection_confirmed(mac(2), before.as_ref(), Some(&new), None));
        assert!(selection_confirmed(mac(2), before.as_ref(), Some(&new), Some(mac(2))));
        // Nothing was running when the selection was made.
        assert!(selection_confirmed(mac(2), None, Some(&old), Some(mac(2))));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod forget_peer_records_tests {
    use super::*;
    use catplay_util::EventReconciler;

    #[test]
    fn both_records_are_removed_independently() {
        let peer = MacAddr6::new(0x02, 0x11, 0x22, 0x33, 0x44, 0x55);
        let dir = std::env::temp_dir().join(format!("catplay-forget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("last_connect");
        let list = dir.join("priority");
        let store = PhonePriorityStore::new(&list);

        // Nothing to remove.
        assert_eq!(remove_peer_records(Some(&cache), &store, peer), Ok(()));

        // A failing cache (a directory) does not skip the priority list.
        fs::create_dir(&cache).unwrap();
        fs::write(&list, format!("{peer}\n")).unwrap();
        assert!(matches!(
            remove_peer_records(Some(&cache), &store, peer),
            Err(CarPlayWirelessGadgetError::LastConnectCache(_))
        ));
        assert!(store.load().unwrap().is_empty());

        // A failing priority list does not skip the cache.
        fs::remove_dir(&cache).unwrap();
        fs::write(&cache, format!("{peer}\n")).unwrap();
        fs::remove_file(&list).unwrap();
        fs::create_dir(&list).unwrap();
        assert!(matches!(
            remove_peer_records(Some(&cache), &store, peer),
            Err(CarPlayWirelessGadgetError::PhonePriority(_))
        ));
        assert!(!cache.exists());

        fs::remove_dir_all(dir).unwrap();
    }

    struct NullSink;
    impl AsyncShutdown for NullSink {}
    impl EventSleeper for NullSink {}
    impl EventReconciler for NullSink { type Error = catplay_carplay::rtsp_frame::RtspError; }
    #[async_trait::async_trait]
    impl AirPlayReceiverSink for NullSink {}

    #[tokio::test]
    async fn failed_forget_preserves_local_peer_records() {
        let peer = MacAddr6::new(0x02, 0x11, 0x22, 0x33, 0x44, 0x55);
        let other = MacAddr6::new(0x02, 0x11, 0x22, 0x33, 0x44, 0x66);
        let dir = std::env::temp_dir().join(format!("catplay-forget-preserve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("last_connect");
        fs::write(&cache, format!("{peer}\n")).unwrap();

        let mut rx = CarPlayWirelessGadget::<NullSink>::new(
            catplay_hap::HomekitStorageFile::memory(),
            None,
            AirPlayServerShared::new(),
            "test",
            "hci-test",
            "iface-test",
            "ssid",
            None,
            false,
            None,
            Some(cache.to_str().unwrap()),
            || NullSink,
        );
        let gadget = rx.child_mut();
        // A manager exists, but its backend is not active, so forget fails.
        let route = catplay_iap2_bt::BluetoothPeerRoute::new(other, catplay_iap2_client::CsmSessionCallbacks::noop);
        gadget.bluetooth = Some(BluetoothManager::new_routed(false, "hci-test", vec![route]).unwrap());
        gadget.selection = Some(PhoneSelection { peer, before: None });
        gadget.recorded_peer = Some(peer);
        gadget.last_bt_peer = Some(other);

        assert!(gadget.forget_phone(peer).await.is_err());
        assert_eq!(gadget.selection.as_ref().map(|selection| selection.peer), Some(peer));
        assert_eq!(gadget.recorded_peer, Some(peer));
        assert_eq!(gadget.last_bt_peer, Some(other));
        assert_eq!(fs::read_to_string(&cache).unwrap(), format!("{peer}\n"));
        fs::remove_dir_all(dir).unwrap();
    }
}
