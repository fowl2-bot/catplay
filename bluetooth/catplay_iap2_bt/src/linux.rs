use super::{BluetoothPeerRoute, registration_admitted, while_registration_live, peer_routes::PeerRoutes};
use std::{io, str::FromStr};
use std::{net::TcpStream, os::fd::OwnedFd, sync::Mutex};
use std::{sync::Arc, time::Duration};

use catplay_bt::{BluetoothBackend, KernelController, KernelControllerHandle, PairingMode, configured_backend, kernel_address, require_kernel_owner, IapConnection, BluezError, BluezManager, CARPLAY_EIR_ACCESSORY, CARPLAY_EIR_PHONE, CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES, HciSocket};
use catplay_iap2_client::{
    CsmRemote, CsmSession, CsmSessionCallback,
    tokio::{AsyncClient, AsyncClientStream},
};
use catplay_util::{EventReconciler, event_select, sleep};
use log::{error, info, warn};
use macaddr::MacAddr6;

#[derive(thiserror::Error, Debug)]
pub enum BluetoothError {
    #[error("Invalid adapter name: {0}")]
    InvalidAdapter(String),
    #[error("BlueZ iAP2 profile registration lost")]
    ProfileLost,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("BlueZ error: {0}")]
    Bluez(#[from] BluezError),
}

pub type BluetoothResult<T> = Result<T, BluetoothError>;

/// Only BlueZ/controller settling statuses are worth retrying. In particular,
/// an HCI socket timeout now takes up to five seconds; repeating that forty
/// times would stall startup for minutes before silently accepting failure.
/// HCI management uses synchronous kernel read/write calls and can wait
/// up to the configured socket timeout when a controller disappears. Never
/// execute those calls on a Tokio executor thread, including current-thread
/// runtimes used by the headless receiver.
async fn run_blocking_hci<T: Send + 'static>(task: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|err| io::Error::other(format!("Bluetooth HCI worker failed: {err}")))?
}

fn transient_hci_error(err: &io::Error) -> bool {
    let description = err.to_string();
    err.kind() == io::ErrorKind::Interrupted || description.contains("status=Busy") || description.contains("status=Not powered")
}

/// BlueZ supplies an RFCOMM socket as an owned Unix fd. Tokio assumes
/// sockets passed to `from_std` are already nonblocking; otherwise an idle
/// peer may block the runtime's executor and prevent service recovery.
fn prepare_rfcomm_socket(fd: OwnedFd) -> io::Result<tokio::net::TcpStream> {
    let socket = TcpStream::from(fd);
    socket.set_nonblocking(true)?;
    tokio::net::TcpStream::from_std(socket)
}

// Conservative initial embedded limit; not a measured hardware capacity.
const MAX_ROUTED_PEERS: usize = 2;

fn peer_admitted(routes: Option<&PeerRoutes<BluetoothPeerRoute>>, peer: MacAddr6) -> bool {
    routes.is_none_or(|routes| routes.get(peer).is_some_and(BluetoothPeerRoute::is_active))
}

// The owner channel closes before radio cleanup completes. Reuse the
// registration epoch's cancellation signal, never publish into a newer epoch.
async fn watch_kernel_registration(
    registration: tokio::sync::watch::Sender<bool>,
    owner_closed: impl std::future::Future<Output = ()>,
) {
    let mut stop = registration.subscribe();
    tokio::select! {
        _ = owner_closed => { registration.send_replace(false); }
        _ = stop.wait_for(|live| !*live) => {}
    }
}

pub struct BluetoothManager {
    hcihacks: bool,
    carplay: bool,
    server: bool,

    enabled: bool,
    mac_addr: Option<String>,
    adapter: String,
    bluez: Option<BluezManager>,
    kernel: Option<KernelController>,
    csm: Option<CsmSessionCallback>,
    routes: Option<PeerRoutes<BluetoothPeerRoute>>,

    last_connect: Arc<Mutex<Option<MacAddr6>>>,
    registration_live: tokio::sync::watch::Sender<bool>,
    admission: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl BluetoothManager {
    pub fn new<T: CsmSession, F: Fn() -> T + Send + Sync + 'static>(
        server: bool,
        hcihacks: bool,
        carplay: bool,
        adapter: &str,
        csm: F,
    ) -> Self {
        let csm: CsmSessionCallback = Arc::new(move || Box::new(csm()));
        Self::with_factory(server, hcihacks, carplay, adapter, Some(csm), None)
    }

    /// Experimental kernel-only registration. No default factory or radio operations.
    pub fn new_routed(server: bool, adapter: &str, routes: Vec<BluetoothPeerRoute>) -> BluetoothResult<Self> {
        if server {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "routed kernel Bluetooth supports accessory mode only").into());
        }
        if routes.len() > MAX_ROUTED_PEERS {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many embedded Bluetooth peer routes").into());
        }
        let routes = PeerRoutes::new(routes.into_iter().map(|route| (route.peer(), route)))?;
        Ok(Self::with_factory(false, true, true, adapter, None, Some(routes)))
    }

    fn with_factory(
        server: bool, hcihacks: bool, carplay: bool, adapter: &str,
        csm: Option<CsmSessionCallback>, routes: Option<PeerRoutes<BluetoothPeerRoute>>,
    ) -> Self {
        Self {
            server,
            hcihacks,
            carplay,

            enabled: false,
            mac_addr: None,
            adapter: adapter.into(),
            bluez: None,
            kernel: None,
            csm,
            routes,
            last_connect: Default::default(),
            registration_live: tokio::sync::watch::channel(false).0,
            admission: Arc::new(|| true),
        }
    }

    /// Registration validity includes D-Bus connection loss, even if BlueZ
    /// never had a chance to send Profile1.Release.
    pub fn is_iap2_registered(&self) -> bool {
        self.kernel.as_ref().is_some_and(|owner| owner.handle().active())
            || self.bluez.as_ref().is_some_and(BluezManager::is_iap2_active)
    }

    /// Observe the exact kernel registration epoch. BlueZ's separate
    /// profile lifecycle is not represented by this subscription.
    pub fn subscribe_iap2_registration(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        let owner = self.kernel.as_ref()?.handle();
        if !owner.active() {
            self.registration_live.send_replace(false);
        }
        Some(self.registration_live.subscribe())
    }

    /// Sets Powered = true on Bluetooth adapter.
    pub async fn start_power(adapter: &str, alias: &str) -> BluetoothResult<()> {
        if configured_backend()? == BluetoothBackend::Kernel {
            require_kernel_owner(adapter)?;
            return Ok(());
        }
        let bluez = BluezManager::new();
        bluez.set_alias(adapter, alias).await?;
        bluez.set_powered(adapter, true).await?;
        Ok(())
    }

    /// Invites trusted iPhone to connect to iAP2 profile.
    pub async fn invite_iphone(adapter: &str, iphone_bt_mac: &MacAddr6) -> BluetoothResult<()> {
        if configured_backend()? == BluetoothBackend::Kernel {
            return Ok(require_kernel_owner(adapter)?.invite(*iphone_bt_mac).await?);
        }
        let bluez = BluezManager::new();
        bluez
            .iap2_connect(adapter, &iphone_bt_mac.to_string())
            .await?;
        Ok(())
    }

    /// Query local MAC address of Bluetooth device.
    ///
    /// Early in the boot process this function may fail, and can be externally retried again in intervals.
    pub async fn query_mac(adapter: &str) -> BluetoothResult<MacAddr6> {
        if configured_backend()? == BluetoothBackend::Kernel {
            return Ok(kernel_address(adapter).await?);
        }
        let bluez = BluezManager::new();
        let addr = bluez.get_address(adapter).await?;
        let mac = MacAddr6::from_str(&addr).map_err(|_| io::Error::other("invalid MAC address"))?;
        Ok(mac)
    }

    /// Starts Bluetooth iAP2 server - requires BlueZ to be running and given HCI device to be active.
    ///
    /// Early in the boot process this function may fail, and can be externally retried again in intervals.
    pub async fn start(&mut self) -> BluetoothResult<()> {
        self.start_with_alias("CatPlay").await
    }

    pub async fn start_with_alias(&mut self, alias: &str) -> BluetoothResult<()> {
        let backend = configured_backend()?;
        if self.routes.is_some() && backend != BluetoothBackend::Kernel {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "routed Bluetooth requires kernel backend").into());
        }
        if backend == BluetoothBackend::Kernel {
            if self.server || !self.carplay || !self.hcihacks {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "kernel Bluetooth supports CarPlay accessory mode only").into());
            }
            let path = std::env::var_os("CATPLAY_BT_STATE_DIR")
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "kernel Bluetooth requires CATPLAY_BT_STATE_DIR"))?;
            self.registration_live.send_replace(false);
            self.registration_live = tokio::sync::watch::channel(true).0;
            let mode = match std::env::var("CATPLAY_BT_PAIRING_MODE").as_deref() {
                Ok("numeric") | Err(std::env::VarError::NotPresent) => PairingMode::NumericComparison,
                Ok("just-works-lab") => PairingMode::JustWorks,
                Ok(_) | Err(_) => {
                    self.registration_live.send_replace(false);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "CATPLAY_BT_PAIRING_MODE must be numeric or just-works-lab",
                    ).into());
                }
            };
            let callback = self.iap_callback(true);
            let owner = KernelController::start_with_mode(&self.adapter, alias, std::path::Path::new(&path), self.server, mode, callback).await;
            let owner = match owner {
                Ok(owner) => owner,
                Err(error) => {
                    self.registration_live.send_replace(false);
                    return Err(error.into());
                }
            };
            let handle = owner.handle();
            self.mac_addr = Some(handle.address().to_string());
            let registration = self.registration_live.clone();
            tokio::spawn(async move {
                watch_kernel_registration(registration, handle.closed()).await;
            });
            self.enabled = true;
            self.kernel = Some(owner);
            return Ok(());
        }
        let bluez = BluezManager::new();
        let adapter = &self.adapter;

        fn parse_hci_number(iface: &str) -> Option<u16> {
            let hci = iface.strip_prefix("hci")?;
            hci.parse::<u16>().ok()
        }

        let adapter_index = match parse_hci_number(&self.adapter) {
            Some(num) => num,
            None => {
                return Err(BluetoothError::InvalidAdapter(self.adapter.clone()));
            }
        };

        info!("Querying Bluez for adapters...");
        let addr = bluez.get_address(adapter).await?;
        info!("Found BT addr = {} at adapter {}", addr, adapter);

        self.mac_addr.replace(addr);
        self.enabled = true;
        self.bluez.replace(bluez);

        // TODO: detect BlueZ restart and re-register
        self.start_iap2().await?;

        // Hosts that deliberately disable HCI advertising tweaks must not
        // open an unnecessary privileged HCI MGMT socket or busy-retry it.
        if !self.hcihacks || !self.carplay {
            return Ok(());
        }

        const HCIHACK_ATTEMPTS: usize = 40;
        const HCIHACKS_DELAY: Duration = Duration::from_millis(50);

        for attempt in 1..=HCIHACK_ATTEMPTS {
            // Sometimes we get MGMT status "Busy" while bluetoothd is still settling.
            match self.do_hcihacks(adapter_index).await {
                Ok(()) => {
                    if self.hcihacks && self.carplay {
                        if attempt == 1 {
                            info!("Applied CarPlay HCI tweaks");
                        } else {
                            info!("Applied CarPlay HCI tweaks after {} attempts", attempt);
                        }
                    }
                    return Ok(());
                }
                Err(err) if attempt < HCIHACK_ATTEMPTS && transient_hci_error(&err) => {
                    sleep(HCIHACKS_DELAY).await;
                }
                Err(err) => {
                    warn!(
                        "CarPlay Bluetooth HCI registration failed at adapter {} after {} attempt(s): {}",
                        self.adapter, attempt, err
                    );
                    return Err(err.into());
                }
            }
        }

        Ok(())
    }

    async fn do_hcihacks(&self, adapter_index: u16) -> io::Result<()> {
        let server = self.server;
        run_blocking_hci(move || {
            let hci = HciSocket::new(adapter_index)?;
            if server {
                hci.add_uuid(CARPLAY_EIR_PHONE)
                    .map_err(|err| io::Error::new(err.kind(), format!("failed to register CarPlay BT iPhone EIR: {err}")))?;
            } else {
                hci.add_uuid(CARPLAY_EIR_ACCESSORY)
                    .map_err(|err| io::Error::new(err.kind(), format!("failed to register CarPlay BT Accessory EIR: {err}")))?;
                hci.set_class(CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES)
                    .map_err(|err| io::Error::new(err.kind(), format!("failed to update HCI class to match CarPlay receiver: {err}")))?;
            }
            Ok(())
        })
        .await
    }

    pub fn get_last_connected(&mut self) -> Option<MacAddr6> {
        *self.last_connect.lock().unwrap()
    }

    /// Drops the last-connected record for `peer`, so a forgotten phone is not
    /// paged again until it connects anew.
    pub fn forget_last_connected(&mut self, peer: MacAddr6) {
        let mut last = self.last_connect.lock().unwrap();
        if *last == Some(peer) {
            *last = None;
        }
    }

    pub fn iap2_pager(&self) -> Option<BluetoothPager> {
        if let Some(owner) = &self.kernel {
            return Some(BluetoothPager::Kernel {
                owner: owner.handle(),
                adapter: self.adapter.clone(),
                registration: self.registration_live.subscribe(),
                admission: self.admission.clone(),
                peer_admission: {
                    let routes = self.routes.clone();
                    Arc::new(move |peer| peer_admitted(routes.as_ref(), peer))
                },
            });
        }
        self.bluez.as_ref()?.iap2_pager().map(BluetoothPager::Bluez)
    }

    pub async fn shutdown(&mut self) {
        self.registration_live.send_replace(false);
        if let Some(owner) = self.kernel.take() {
            if let Err(error) = owner.shutdown().await {
                warn!("Kernel Bluetooth shutdown failed: {error}");
            }
        }
        if let Some(bluez) = self.bluez.as_mut() {
            bluez.unregister_iap2_and_wait().await;
        }
        self.bluez.take();
        self.enabled = false;
    }

    pub fn set_connection_admission(&mut self, admission: impl Fn() -> bool + Send + Sync + 'static) {
        self.admission = Arc::new(admission);
    }

    /// Removes a bonded phone from the active Bluetooth backend.
    pub async fn forget_device(&self, addr: MacAddr6) -> BluetoothResult<()> {
        if let Some(owner) = &self.kernel {
            owner.handle().forget(addr).await?;
            return Ok(());
        }
        if let Some(bluez) = &self.bluez {
            bluez.remove_device(&self.adapter, addr).await?;
            return Ok(());
        }
        Err(BluetoothError::Bluez(catplay_bt::BluezError::Task(
            "Bluetooth backend not active".into(),
        )))
    }

    /// Removes a stale BlueZ device record/bond using documented BlueZ APIs.
    /// This is opt-in recovery; it does not run automatically on every startup.
    pub async fn remove_bluez_device(&self, addr: MacAddr6) -> BluetoothResult<()> {
        let Some(bluez) = self.bluez.as_ref() else {
            return Err(BluetoothError::Bluez(catplay_bt::BluezError::Task(
                "BlueZ backend not active".into(),
            )));
        };
        bluez.remove_device(&self.adapter, addr).await?;
        Ok(())
    }

    pub fn bluez(&self) -> Option<&BluezManager> {
        self.bluez.as_ref()
    }

    pub fn set_just_works_gate(&self, gate: impl Fn(&str, &str) -> bool + Send + Sync + 'static) -> bool {
        self.bluez
            .as_ref()
            .is_some_and(|bluez| bluez.set_just_works_gate(gate))
    }

    async fn start_iap2(&mut self) -> BluetoothResult<()> {
        self.registration_live.send_replace(false);
        self.registration_live = tokio::sync::watch::channel(true).0;
        let callback = self.iap_callback(false);
        self.bluez.as_mut().unwrap().register_iap2(self.server, callback).await?;
        info!("Started iAP2 Bluetooth server");
        Ok(())
    }

    fn iap_callback(&self, kernel: bool) -> impl Fn(IapConnection) -> bool + Send + Sync + 'static {
        let registration = self.registration_live.subscribe();
        let admission = self.admission.clone();
        let csm = self.csm.clone();
        let routes = self.routes.clone();
        let server = self.server;
        let handle = tokio::runtime::Handle::current();
        let last_connect = self.last_connect.clone();
        // Owner destruction (including radio failure) closes this channel.
        let lifetime = kernel.then(|| tokio::sync::watch::channel(()).0);
        let permits = Arc::new(tokio::sync::Semaphore::new(if routes.is_some() { MAX_ROUTED_PEERS } else { 8 }));
        move |mut conn| {
            if !registration_admitted(&registration, admission.as_ref()) { return false; }
            // Acquire the per-peer permit before scheduling any work.
            let (csm, route_obj, route, route_permit, last_connect) = if let Some(routes) = &routes {
                let Some(route) = routes.get(conn.peer) else { return false; };
                if !route.is_active() { return false; }
                let Ok(permit) = route.permit.clone().try_acquire_owned() else { return false; };
                (None, Some(route.clone()), Some(route.live.subscribe()), Some(permit), route.last_connect.clone())
            } else {
                let Some(csm) = &csm else { return false; };
                (Some(csm.clone()), None, None, None, last_connect.clone())
            };
            let permit = if kernel {
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    warn!("Kernel Bluetooth session limit reached");
                    return false;
                };
                Some(permit)
            } else { None };
            let link_guard = conn.take_link_guard();
            let socket = match prepare_rfcomm_socket(conn.socket) {
                Ok(socket) => socket,
                Err(err) => {
                    error!("Failed to wrap Bluetooth socket: {}", err);
                    return false;
                }
            };
            if !registration_admitted(&registration, admission.as_ref()) || route.as_ref().is_some_and(|live| !*live.borrow()) { return false; }
            let previous = *last_connect.lock().unwrap();
            if previous == Some(conn.peer) {
                info!("Bluetooth iAP2 reconnect from peer: {}", conn.peer);
            } else {
                info!("Bluetooth iAP2 fresh connection from peer: {}", conn.peer);
            }
            if route_obj.is_none() {
                last_connect.lock().unwrap().replace(conn.peer);
            }
            let registration = registration.clone();
            let admission = admission.clone();
            let mut stopped = lifetime.as_ref().map(|owner| owner.subscribe());
            handle.spawn(async move {
                let _link_guard = link_guard;
                let _permit = permit;
                let _route_permit = route_permit;
                if !registration_admitted(&registration, admission.as_ref()) || route.as_ref().is_some_and(|live| !*live.borrow()) { return; }
                let session = if let Some(route_obj) = route_obj.as_ref() {
                    // Atomically recheck liveness and invoke the factory. A
                    // deactivated route must never construct a session.
                    let Some(session) = route_obj.session_if_active() else {
                        return;
                    };
                    route_obj.record_last_connected(conn.peer);
                    session
                } else {
                    (csm.as_ref().unwrap())()
                };
                let task = AsyncClient::new(server, CsmRemote::bluetooth(conn.peer, conn.local), session);
                let mut t = AsyncClientStream::new(task.0, task.1, socket);
                while_registration_live(registration, async {
                    tokio::select! {
                        biased;
                        _ = async {
                            match route {
                                Some(mut receiver) => { let _ = receiver.wait_for(|live| !*live).await; }
                                None => std::future::pending::<()>().await,
                            }
                        } => {}
                        _ = async {
                            match stopped.as_mut() {
                                Some(receiver) => { let _ = receiver.changed().await; }
                                None => std::future::pending::<()>().await,
                            }
                        } => {}
                        _ = async {
                            loop {
                                if !admission() { return; }
                                if let Err(err) = t.reconcile().await {
                                    warn!("Reached final/error state for Bluetooth iAP2 session with {}: {}", conn.peer, err);
                                    return;
                                }
                                event_select!(t);
                            }
                        } => {}
                    }
                }).await;
            });
            true
        }
    }
}

/// A paging handle bound to the exact backend registration, never a global
/// lookup that could retarget a late invitation to a replacement controller.
#[derive(Clone)]
pub enum BluetoothPager {
    Bluez(catplay_bt::Iap2Pager),
    Kernel {
        owner: KernelControllerHandle,
        adapter: String,
        registration: tokio::sync::watch::Receiver<bool>,
        admission: Arc<dyn Fn() -> bool + Send + Sync>,
        peer_admission: Arc<dyn Fn(MacAddr6) -> bool + Send + Sync>,
    },
}

impl BluetoothPager {
    pub async fn connect(&self, adapter: &str, addr: &str, admit: impl Fn() -> bool + Send + Sync + 'static) -> BluetoothResult<()> {
        match self {
            Self::Bluez(pager) => Ok(pager.connect(adapter, addr, admit).await?),
            Self::Kernel { owner, adapter: expected, registration, admission, peer_admission } => {
                if expected != adapter {
                    return Err(BluetoothError::InvalidAdapter(adapter.to_owned()));
                }
                let peer = MacAddr6::from_str(addr).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth peer address"))?;
                let registration = registration.clone();
                let admission = admission.clone();
                let peer_admission = peer_admission.clone();
                let gate = Arc::new(move || registration_admitted(&registration, admission.as_ref()) && peer_admission(peer) && admit());
                Ok(owner.invite_admitted(peer, gate).await?)
            }
        }
    }
}

impl Drop for BluetoothManager {
    fn drop(&mut self) {
        // Close admission first, then remove the old unique D-Bus connection
        // and its profiles. Old callbacks retain only the revoked receiver.
        self.registration_live.send_replace(false);
        if let Some(bluez) = self.bluez.as_mut() {
            bluez.unregister_iap2();
        }
    }
}

#[cfg(test)]
mod runtime_rfcomm_socket_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_hci_worker_does_not_block_tokio_executor() {
        // This test never contacts the Bluetooth stack. It simulates a
        // blocked kernel MGMT read using a standard channel on a worker.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            run_blocking_hci(move || {
                let _ = started_tx.send(());
                release_rx.recv().map_err(io::Error::other)?;
                Ok(27)
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .expect("blocking job starved Tokio executor")
            .unwrap();
        // The underlying operation is still blocked, but Tokio can progress
        // and deliver the signal above independently of that synchronous IO.
        assert!(!task.is_finished());
        release_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap().unwrap(), 27);
    }

    #[test]
    fn only_transient_hci_errors_retry() {
        assert!(transient_hci_error(&io::Error::other("MGMT failed (status=Busy)")));
        assert!(transient_hci_error(&io::Error::other("MGMT failed early (status=Not powered)")));
        assert!(transient_hci_error(&io::Error::from(io::ErrorKind::Interrupted)));
        for err in [
            io::Error::other("MGMT failed (status=Permission denied)"),
            io::Error::other("MGMT failed (status=Invalid index)"),
            io::Error::from(io::ErrorKind::TimedOut),
            io::Error::from(io::ErrorKind::WouldBlock),
        ] {
            assert!(!transient_hci_error(&err), "non-transient HCI failure retried: {err}");
        }
    }

    #[test]
    fn routed_configuration_rejects_empty_duplicate_and_excess_peers() {
        use catplay_iap2_client::CsmSessionCallbacks;
        let route = |n| BluetoothPeerRoute::new(MacAddr6::new(2, 0, 0, 0, 0, n), CsmSessionCallbacks::noop);
        assert!(BluetoothManager::new_routed(false, "hci0", vec![]).is_err());
        assert!(BluetoothManager::new_routed(true, "hci0", vec![route(1)]).is_err());
        assert!(BluetoothManager::new_routed(false, "hci0", vec![route(1), route(1)]).is_err());
        assert!(BluetoothManager::new_routed(false, "hci0", vec![route(1), route(2), route(3)]).is_err());
        assert!(BluetoothManager::new_routed(false, "hci0", vec![route(1), route(2)]).is_ok());
    }

    #[tokio::test]
    async fn kernel_callback_routes_two_peers_and_revokes_independently() {
        use catplay_iap2_client::CsmSessionCallbacks;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let peer = |n| MacAddr6::new(2, 0, 0, 0, 0, n);
        let count_a = Arc::new(AtomicUsize::new(0));
        let count_b = Arc::new(AtomicUsize::new(0));
        let make_route = |n, count: Arc<AtomicUsize>| BluetoothPeerRoute::new(peer(n), move || {
            count.fetch_add(1, Ordering::SeqCst);
            CsmSessionCallbacks::noop()
        });
        let a = make_route(1, count_a.clone());
        let b = make_route(2, count_b.clone());
        let manager = BluetoothManager::new_routed(false, "hci0", vec![a.clone(), b.clone()]).unwrap();
        manager.registration_live.send_replace(true);
        let callback = manager.iap_callback(true);
        // Real callback path, but local Unix socket pairs instead of Bluetooth.
        let connect = |n| {
            let (socket, remote) = UnixStream::pair().unwrap();
            (callback(IapConnection::new(false, socket.into(), peer(n), peer(99))), remote)
        };
        let (accepted_a, _remote_a) = connect(1);
        let (accepted_b, _remote_b) = connect(2);
        assert!(accepted_a && accepted_b);
        assert!(!connect(3).0);
        assert!(!connect(1).0);
        assert!(!connect(2).0);
        assert!(manager.last_connect.lock().unwrap().is_none());

        tokio::time::timeout(Duration::from_secs(2), async {
            while count_a.load(Ordering::SeqCst) == 0 || count_b.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(count_a.load(Ordering::SeqCst), 1);
        assert_eq!(count_b.load(Ordering::SeqCst), 1);
        // Routed last_connected is recorded inside the spawned session task,
        // so it is only observable once that task has been polled (the busy
        // count wait above guarantees it), never synchronously after connect.
        assert_eq!(a.last_connected(), Some(peer(1)));
        assert_eq!(b.last_connected(), Some(peer(2)));

        a.deactivate();
        assert!(!peer_admitted(manager.routes.as_ref(), peer(1)));
        assert!(peer_admitted(manager.routes.as_ref(), peer(2)));
        assert!(!connect(1).0);
        tokio::time::timeout(Duration::from_secs(2), async {
            while a.permit.available_permits() == 0 { tokio::task::yield_now().await; }
        }).await.unwrap();
        assert_eq!(b.permit.available_permits(), 0);
        assert!(!connect(3).0);
        manager.registration_live.send_replace(false);
        assert!(!connect(2).0);
        tokio::time::timeout(Duration::from_secs(2), async {
            while b.permit.available_permits() == 0 { tokio::task::yield_now().await; }
        }).await.unwrap();
    }

    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    #[tokio::test]
    async fn bluez_owned_fd_is_nonblocking_before_tokio_handoff() {
        // A local socketpair exercises the exact ownership/flags path without
        // opening any radio, HCI device, or D-Bus service.
        let (left, _right) = UnixStream::pair().unwrap();
        left.set_nonblocking(false).unwrap();
        let stream = prepare_rfcomm_socket(OwnedFd::from(left)).unwrap();
        let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags & libc::O_NONBLOCK, 0);
    }
}


#[cfg(test)]
mod registration_health_tests {
    use super::*;
    use tokio::sync::{oneshot, watch};

    #[tokio::test]
    async fn kernel_owner_loss_revokes_exact_epoch() {
        let (registration, mut observed) = watch::channel(true);
        let (new_registration, replacement) = watch::channel(true);
        let (owner, gone) = oneshot::channel::<()>();
        let monitor = tokio::spawn(watch_kernel_registration(registration, async {
            let _ = gone.await;
        }));
        drop(owner);
        observed.wait_for(|live| !*live).await.unwrap();
        monitor.await.unwrap();
        assert!(!*observed.borrow());
        assert!(*replacement.borrow());
        drop(new_registration);
    }

    #[tokio::test]
    async fn shutdown_stops_registration_watcher_while_owner_alive() {
        let (registration, observed) = watch::channel(true);
        let monitor = tokio::spawn(watch_kernel_registration(
            registration.clone(), std::future::pending(),
        ));
        registration.send_replace(false);
        tokio::time::timeout(Duration::from_secs(1), monitor).await.unwrap().unwrap();
        assert!(!*observed.borrow());
    }
}
