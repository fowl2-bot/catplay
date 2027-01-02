//! Single-owner controller service. Only this task issues MGMT commands.
use macaddr::MacAddr6;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::{Duration, interval},
};

use super::{
    bonds::{self, BondMode, Keys, Store},
    mgmt::{self, Management},
    pairing::{self, Confirmation, PairingMode, Policy},
    socket, transport,
};
use crate::{
    BluetoothBackend, CARPLAY_EIR_ACCESSORY, CARPLAY_EIR_PHONE, CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES, IAP_CLIENT_UUID, IAP_SERVER_UUID,
    IapConnection, MgmtEv, MgmtOp, MgmtStatus, PairedDevice, PairingRequest, PairingStore,
    backend_metrics, metrics::{ConnectAttemptGuard, elapsed_ms},
    uuid_string_to_mgmt_le_bytes,
};

const MGMT_DEV_DISCONN_LOCAL_HOST: u8 = 0x02;
const LOCAL_DISCONNECT_GRACE: Duration = Duration::from_secs(15);

type Callback = Arc<dyn Fn(IapConnection) -> bool + Send + Sync>;
type Admission = Arc<dyn Fn() -> bool + Send + Sync>;
type Trusted = Arc<RwLock<BTreeSet<[u8; 6]>>>;
type Reply = oneshot::Sender<io::Result<()>>;

#[derive(Clone)]
struct ActiveLinks(Arc<Mutex<ActiveLinkSet>>);

struct ActiveLinkSet {
    next_id: u64,
    tokens: BTreeMap<[u8; 6], BTreeSet<u64>>,
}

impl ActiveLinkSet {
    fn new() -> Self {
        Self {
            next_id: 0,
            tokens: BTreeMap::new(),
        }
    }

    fn insert(&mut self, peer: [u8; 6]) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.tokens.entry(peer).or_default().insert(self.next_id);
        self.next_id
    }

    fn remove(&mut self, peer: [u8; 6]) -> bool {
        self.tokens.remove(&peer).is_some_and(|tokens| !tokens.is_empty())
    }

    fn remove_token(&mut self, peer: [u8; 6], token: u64) {
        let Some(tokens) = self.tokens.get_mut(&peer) else {
            return;
        };
        tokens.remove(&token);
        if tokens.is_empty() {
            self.tokens.remove(&peer);
        }
    }
}

struct ActiveLinkGuard {
    links: ActiveLinks,
    peer: [u8; 6],
    token: u64,
}

impl Drop for ActiveLinkGuard {
    fn drop(&mut self) {
        self.links
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_token(self.peer, self.token);
    }
}

impl ActiveLinks {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(ActiveLinkSet::new())))
    }

    fn insert(&self, peer: [u8; 6]) -> ActiveLinkGuard {
        let token = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(peer);
        ActiveLinkGuard {
            links: self.clone(),
            peer,
            token,
        }
    }

    fn remove(&self, peer: [u8; 6]) -> bool {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(peer)
    }

    fn contains(&self, peer: [u8; 6]) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tokens
            .contains_key(&peer)
    }
}

/// Shared read-only view of the durable bond keys. The controller updates it
/// after the exclusive store write succeeds; readers never touch the store.
#[derive(Clone)]
struct BondSnapshot(Arc<RwLock<BTreeSet<[u8; 6]>>>);

impl BondSnapshot {
    fn from_keys(keys: &Keys) -> Self {
        Self(Arc::new(RwLock::new(keys.keys().copied().collect())))
    }

    fn insert(&self, address: [u8; 6]) {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(address);
    }

    fn remove(&self, address: [u8; 6]) {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&address);
    }

    fn list(&self, links: &ActiveLinks) -> Vec<PairedDevice> {
        let addresses: Vec<[u8; 6]> = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        let mut devices: Vec<PairedDevice> = addresses
            .into_iter()
            .map(|address| PairedDevice {
                addr: socket::from_wire(address),
                name: None,
                connected: links.contains(address),
            })
            .collect();
        devices.sort_by_key(|device| device.addr.into_array());
        devices
    }
}

struct LocalDisconnects(BTreeMap<[u8; 6], Instant>);

impl LocalDisconnects {
    const fn new() -> Self {
        Self(BTreeMap::new())
    }

    fn mark(&mut self, address: [u8; 6]) {
        let now = Instant::now();
        self.0.retain(|_, deadline| *deadline > now);
        self.0.insert(address, now + LOCAL_DISCONNECT_GRACE);
    }

    fn clear(&mut self, address: [u8; 6]) {
        self.0.remove(&address);
    }

    fn take(&mut self, address: [u8; 6]) -> bool {
        self.0
            .remove(&address)
            .is_some_and(|deadline| Instant::now() <= deadline)
    }
}

enum Command {
    OpenPairing(Instant, PairingMode, Option<Reply>),
    Disconnect(MacAddr6, Reply),
    Forget(MacAddr6, Reply),
    Invite(MacAddr6, Admission, Reply),
}

#[derive(Clone)]
pub struct ControllerHandle {
    tx: mpsc::Sender<Command>,
    pairing: PairingStore,
    address: MacAddr6,
    window: Arc<AtomicBool>,
    mode: PairingMode,
    bonds: BondSnapshot,
    links: ActiveLinks,
}

impl ControllerHandle {
    pub fn address(&self) -> MacAddr6 {
        self.address
    }
    pub fn active(&self) -> bool {
        !self.tx.is_closed()
    }
    /// Resolves when this exact owner stops accepting commands, including
    /// listener failure. Does not wait for asynchronous radio cleanup.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }
    pub fn pairing_mode(&self) -> PairingMode {
        self.mode
    }
    pub fn pending_pairing(&self) -> Option<PairingRequest> {
        self.pairing.get_pending()
    }
    pub fn resolve_pairing(&self, expected: &PairingRequest, accept: bool) -> bool {
        self.active() && self.pairing.resolve_if_current(expected, accept)
    }

    /// Bonded peers as a read-only snapshot. Never opens or locks the bond
    /// store; names are not tracked by the kernel backend.
    pub fn paired_devices(&self) -> Vec<PairedDevice> {
        self.bonds.list(&self.links)
    }

    async fn command(&self, make: impl FnOnce(Reply) -> Command) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        let closed = || io::Error::new(io::ErrorKind::NotConnected, "kernel Bluetooth owner stopped");
        self.tx.send(make(tx)).await.map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }

    /// Called only in response to a deliberate local operator action.
    pub fn pairing_open(&self) -> bool {
        self.active() && self.window.load(Ordering::Acquire)
    }

    pub async fn open_pairing(&self) -> io::Result<()> {
        self.command(|reply| {
            Command::OpenPairing(Instant::now() + Duration::from_secs(2), self.mode, Some(reply))
        })
        .await
    }

    pub fn try_open_pairing(&self) -> io::Result<()> {
        self.tx
            .try_send(Command::OpenPairing(Instant::now() + Duration::from_secs(2), self.mode, None))
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "kernel Bluetooth owner unavailable or busy"))
    }

    pub async fn open_just_works_pairing(&self) -> io::Result<()> {
        if self.mode != PairingMode::JustWorks {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Just Works pairing requires controller Just Works lab mode",
            ));
        }
        self.command(|reply| {
            Command::OpenPairing(Instant::now() + Duration::from_secs(2), PairingMode::JustWorks, Some(reply))
        })
        .await
    }

    pub fn try_open_just_works_pairing(&self) -> io::Result<()> {
        if self.mode != PairingMode::JustWorks {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Just Works pairing requires controller Just Works lab mode",
            ));
        }
        self.tx
            .try_send(Command::OpenPairing(Instant::now() + Duration::from_secs(2), PairingMode::JustWorks, None))
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "kernel Bluetooth owner unavailable or busy"))
    }
    pub async fn disconnect(&self, peer: MacAddr6) -> io::Result<()> {
        self.command(|reply| Command::Disconnect(peer, reply)).await
    }
    pub async fn forget(&self, peer: MacAddr6) -> io::Result<()> {
        self.command(|reply| Command::Forget(peer, reply)).await
    }
    pub async fn invite(&self, peer: MacAddr6) -> io::Result<()> {
        self.invite_admitted(peer, Arc::new(|| true)).await
    }

    pub async fn invite_admitted(&self, peer: MacAddr6, admission: Admission) -> io::Result<()> {
        if !admission() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Bluetooth admission revoked"));
        }
        self.command(|reply| Command::Invite(peer, admission, reply))
            .await
    }
}

pub struct Controller {
    handle: ControllerHandle,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<io::Result<()>>>,
}

fn addr_payload(address: [u8; 6]) -> [u8; 7] {
    let mut payload = [0; 7];
    payload[..6].copy_from_slice(&address);
    payload
}

// MGMT carries a typed address: BR/EDR, LE public or LE random.
fn typed_event_address(data: &[u8]) -> Option<[u8; 7]> {
    let address: [u8; 7] = data.get(..7)?.try_into().ok()?;
    if address[6] > 2 || address[..6] == [0; 6] {
        return None;
    }
    Some(address)
}

fn event_address(data: &[u8]) -> Option<[u8; 6]> {
    let address = typed_event_address(data)?;
    (address[6] == 0).then(|| address[..6].try_into().unwrap())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Bluetooth management event")
}

async fn discoverable(mgmt: &mut Management, enabled: bool) -> io::Result<()> {
    let seconds = if enabled { pairing::WINDOW.as_secs() as u16 } else { 0 };
    let [lo, hi] = seconds.to_le_bytes();
    mgmt.command(MgmtOp::SetDiscoverable, &[u8::from(enabled), lo, hi])
        .await?;
    Ok(())
}

async fn close_pairing(mgmt: &mut Management) -> io::Result<()> {
    // Closing bond admission is unconditional. Linux rejects SetDiscoverable
    // even with value zero if connectability is already disabled.
    let bondable = mgmt.set(MgmtOp::SetBondable, false).await;
    let discoverability = match mgmt.info().await {
        Ok(info) if info.settings & mgmt::DISCOVERABLE != 0 => discoverable(mgmt, false).await,
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    };
    bondable.and(discoverability)
}

// A peer may disconnect before a queued pairing response reaches MGMT.
// Only this well-defined race is benign; transport/protocol faults propagate.
async fn pairing_reply(mgmt: &mut Management, op: MgmtOp, address: [u8; 6]) -> io::Result<bool> {
    pairing_reply_typed(mgmt, op, addr_payload(address)).await
}

async fn pairing_reply_typed(mgmt: &mut Management, op: MgmtOp, address: [u8; 7]) -> io::Result<bool> {
    match mgmt.command(op, &address).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(false),
        // Linux user_pairing_resp maps a missing LE SMP channel/state to
        // MGMT_STATUS_FAILED even when the ACL connection still exists.
        // An unsupported LE peer's negative reply must not stop Classic.
        // Match the exact completed command/status, never generic IO errors
        // or positive replies (which can authorize a bond).
        Err(error)
            if matches!(address[6], 1 | 2)
                && matches!(op, MgmtOp::UserConfirmNegReply | MgmtOp::UserPasskeyNegReply)
                && mgmt::failed_with_status(&error, op, MgmtStatus::Failed) =>
        {
            log::debug!("LE pairing rejection no longer has a live SMP request");
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn io_capability(mode: PairingMode) -> u8 {
    match mode {
        // Both modes advertise DisplayYesNo: the receiver has a local UI that can
        // display pairing state and accept/reject. For Just Works, NoInputNoOutput
        // would make Linux auto-accept the HCI confirmation without emitting
        // MGMT UserConfirmRequest, so userspace could not record explicit consent
        // before admitting the link key. DisplayYesNo preserves the confirm_hint=1
        // UserConfirmRequest path for unauthenticated Just Works on real kernels.
        PairingMode::NumericComparison | PairingMode::JustWorks => 1, // DisplayYesNo
    }
}

fn security_level(mode: PairingMode) -> u8 {
    match mode {
        PairingMode::NumericComparison => socket::BT_SECURITY_HIGH,
        PairingMode::JustWorks => socket::BT_SECURITY_MEDIUM,
    }
}

async fn configure(
    mgmt: &mut Management,
    keys: &Keys,
    alias: &str,
    phone: bool,
    mode: PairingMode,
) -> io::Result<()> {
    if alias.len() > 248 || alias.as_bytes().contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth alias"));
    }
    close_pairing(mgmt).await?;
    mgmt.set(MgmtOp::SetSsp, true).await?;
    mgmt.set(MgmtOp::SetDebugKeys, false).await?;
    mgmt.command(MgmtOp::SetIoCapability, &[io_capability(mode)]).await?;
    mgmt.command(MgmtOp::LoadLinkKeys, &bonds::load_payload(keys))
        .await?;
    let mut name = [0; 260];
    name[..alias.len()].copy_from_slice(alias.as_bytes());
    mgmt.command(MgmtOp::SetLocalName, &name).await?;
    let mut uuid = uuid_string_to_mgmt_le_bytes(if phone { CARPLAY_EIR_PHONE } else { CARPLAY_EIR_ACCESSORY })
        .map_err(io::Error::other)?
        .to_vec();
    uuid.push(0);
    mgmt.command(MgmtOp::RemoveUuid, &[0; 16]).await?;
    mgmt.command(MgmtOp::AddUuid, &uuid).await?;
    if !phone {
        let mut class = CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES;
        class.reverse();
        mgmt.command(MgmtOp::SetDevClass, &class).await?;
    }
    mgmt.set(MgmtOp::SetPowered, true).await?;
    mgmt.set(MgmtOp::SetConnectable, true).await?;
    Ok(())
}

impl Controller {
    /// The deployment must stop bluetoothd and prohibit competing MGMT clients.
    /// Binding SDP before mutation prevents another SDP service on this adapter.
    /// The private state directory also serves as a process ownership lock.
    pub async fn start(
        adapter: &str,
        alias: &str,
        state: &Path,
        phone: bool,
        on_connection: impl Fn(IapConnection) -> bool + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_with_mode(adapter, alias, state, phone, PairingMode::NumericComparison, on_connection).await
    }

    pub async fn start_with_mode(
        adapter: &str,
        alias: &str,
        state: &Path,
        phone: bool,
        mode: PairingMode,
        on_connection: impl Fn(IapConnection) -> bool + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let index = mgmt::parse_adapter(adapter)?;
        let mut mgmt = Management::new(index)?;
        let info = mgmt.info().await?;
        let store = Store::open(state, info.address)?;
        let keys = store.read(mode.bond_mode())?;
        let listener = transport::Listener::bind(info.address, phone, security_level(mode))?;
        if let Err(err) = configure(&mut mgmt, &keys, alias, phone, mode).await {
            // No listener is exposed on incomplete setup. A timed-out
            // management socket is not safe for subsequent commands.
            if close_pairing(&mut mgmt).await.is_err() {
                if let Ok(mut fresh) = Management::new(index) {
                    let _ = close_pairing(&mut fresh).await;
                }
            }
            return Err(err);
        }
        let trusted: Trusted = Arc::new(RwLock::new(keys.keys().copied().collect()));
        let bonds = BondSnapshot::from_keys(&keys);
        let pairing = PairingStore::default();
        let (tx, rx) = mpsc::channel(8);
        let (stop, stop_rx) = oneshot::channel();
        let window = Arc::new(AtomicBool::new(false));
        let active_links = ActiveLinks::new();
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: info.address,
            window: window.clone(),
            mode,
            bonds: bonds.clone(),
            links: active_links.clone(),
        };
        let callback: Callback = Arc::new(on_connection);
        let adapter_for_registration = adapter.to_owned();
        let adapter = adapter.to_owned();
        let listener_trusted = trusted.clone();
        let listener_callback = callback.clone();
        let listener_active_links = active_links.clone();
        let task = tokio::spawn(async move {
            let result = tokio::select! {
                result = listener.run(move |mut conn| {
                    conn.set_link_guard(Box::new(listener_active_links.insert(socket::to_wire(conn.peer))));
                    listener_callback(conn)
                }, move |peer| {
                    listener_trusted.read().unwrap().contains(&socket::to_wire(peer))
                }) => result,
                result = run(&mut mgmt, &store, bonds, keys, trusted, pairing, &adapter, info.address, phone, mode, callback, rx, window.clone(), active_links) => result,
                _ = stop_rx => Ok(()),
            };
            window.store(false, Ordering::Release);
            // The listener and outbound connection tasks have been dropped.
            // Always close radio pairing admission, even on owner failure.
            let cleanup = match close_pairing(&mut mgmt).await {
                Ok(()) => Ok(()),
                Err(_) => match Management::new(index) {
                    Ok(mut fresh) => close_pairing(&mut fresh).await,
                    Err(err) => Err(err),
                },
            };
            let result = result.and(cleanup);
            if let Err(error) = &result {
                log::warn!("Kernel Bluetooth controller stopped: {error}");
            }
            result
        });
        let controller = Self {
            handle,
            stop: Some(stop),
            task: Some(task),
        };
        crate::backend::register_kernel_owner(&adapter_for_registration, controller.handle())?;
        Ok(controller)
    }

    pub fn handle(&self) -> ControllerHandle {
        self.handle.clone()
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.task.take().unwrap().await.map_err(io::Error::other)?
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // Detach rather than abort: the owner must close the pairing window.
        // The directory lock remains held until that cleanup completes.
    }
}

type Pending = (PairingRequest, oneshot::Receiver<bool>, [u8; 6]);

async fn response(pending: &mut Option<Pending>) -> bool {
    match pending {
        Some((_, rx, _)) => rx.await.unwrap_or(false),
        None => std::future::pending().await,
    }
}

async fn forget(
    mgmt: &mut Management,
    store: &Store,
    bonds: &BondSnapshot,
    keys: &mut Keys,
    trusted: &Trusted,
    address: [u8; 6],
    mode: PairingMode,
    local_disconnects: &mut LocalDisconnects,
) -> io::Result<()> {
    if keys.contains_key(&address) {
        let mut next = keys.clone();
        next.remove(&address);
        store.write(mode.bond_mode(), &next)?;
        *keys = next;
        bonds.remove(address);
    }
    trusted.write().unwrap().remove(&address);
    let mut payload = addr_payload(address).to_vec();
    payload.push(1); // disconnect
    local_disconnects.mark(address);
    match mgmt.command(MgmtOp::UnpairDevice, &payload).await {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotConnected => {
            local_disconnects.clear(address);
            Ok(())
        }
        Err(err) => {
            local_disconnects.clear(address);
            Err(err)
        }
    }
}

async fn run(
    mgmt: &mut Management,
    store: &Store,
    bonds: BondSnapshot,
    mut keys: Keys,
    trusted: Trusted,
    pairing: PairingStore,
    adapter: &str,
    local: MacAddr6,
    phone: bool,
    mode: PairingMode,
    callback: Callback,
    mut commands: mpsc::Receiver<Command>,
    window: Arc<AtomicBool>,
    active_links: ActiveLinks,
) -> io::Result<()> {
    let mut policy = Policy::new();
    let mut pending: Option<Pending> = None;
    let mut pairing_started: Option<Instant> = None;
    let mut local_disconnects = LocalDisconnects::new();
    let mut timer = interval(Duration::from_millis(200));
    let mut invites = JoinSet::new();
    let mut window_active = false;
    loop {
        tokio::select! {
            _ = timer.tick() => {
                let now = Instant::now();
                if let Some(address) = policy.expire(now) {
                    if let Some(started) = pairing_started.take() {
                        backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                    }
                    if pending.take().is_some() {
                        pairing_reply(mgmt, MgmtOp::UserConfirmNegReply, address).await?;
                    } else {
                        forget(mgmt, store, &bonds, &mut keys, &trusted, address, mode, &mut local_disconnects).await?;
                    }
                }
                if window_active && !policy.is_open(now) {
                    close_pairing(mgmt).await?;
                    window_active = false;
                    window.store(false, Ordering::Release);
                }
            }
            accepted = response(&mut pending) => {
                let (request, _, address) = pending.take().unwrap();
                let started = pairing_started;
                let now = Instant::now();
                if accepted && policy.can_confirm(&request, now) {
                    if !pairing_reply(mgmt, MgmtOp::UserConfirmReply, address).await? {
                        policy.cancel();
                        pairing_started = None;
                        if let Some(started) = started {
                            backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                        }
                    } else if !policy.confirm(&request, Instant::now()) {
                        forget(mgmt, store, &bonds, &mut keys, &trusted, address, mode, &mut local_disconnects).await?;
                        policy.cancel();
                        pairing_started = None;
                        if let Some(started) = started {
                            backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                        }
                    }
                } else {
                    policy.cancel();
                    pairing_reply(mgmt, MgmtOp::UserConfirmNegReply, address).await?;
                    pairing_started = None;
                    if let Some(started) = started {
                        backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                    }
                }
            }
            command = commands.recv() => match command {
                None => return Ok(()),
                Some(Command::OpenPairing(deadline, requested_mode, reply)) => {
                    if Instant::now() >= deadline {
                        if let Some(reply) = reply {
                            let _ = reply.send(Err(io::Error::new(io::ErrorKind::TimedOut, "pairing action expired")));
                        }
                        continue;
                    }
                    if requested_mode != mode {
                        if let Some(reply) = reply {
                            let _ = reply.send(Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "pairing mode does not match controller mode",
                            )));
                        }
                        continue;
                    }
                    if !policy.is_open(Instant::now()) {
                        if let Some(address) = policy.expire(Instant::now()) {
                            if let Some(started) = pairing_started.take() {
                                backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                            }
                            if pending.take().is_some() {
                                pairing_reply(mgmt, MgmtOp::UserConfirmNegReply, address).await?;
                            } else {
                                forget(mgmt, store, &bonds, &mut keys, &trusted, address, mode, &mut local_disconnects).await?;
                            }
                        }
                        mgmt.command(MgmtOp::SetIoCapability, &[io_capability(mode)]).await?;
                        mgmt.set(MgmtOp::SetBondable, true).await?;
                        discoverable(mgmt, true).await?;
                        policy.open(Instant::now(), mode);
                        window_active = true;
                        window.store(true, Ordering::Release);
                    }
                    if let Some(reply) = reply { let _ = reply.send(Ok(())); }
                }
                Some(Command::Disconnect(peer, reply)) => {
                    let address = socket::to_wire(peer);
                    local_disconnects.mark(address);
                    let result = mgmt.command(MgmtOp::Disconnect, &addr_payload(address)).await.map(drop);
                    if result.is_err() {
                        local_disconnects.clear(address);
                    }
                    let _ = reply.send(result);
                }
                Some(Command::Forget(peer, reply)) => {
                    let address = socket::to_wire(peer);
                    let result = forget(
                        mgmt,
                        store,
                        &bonds,
                        &mut keys,
                        &trusted,
                        address,
                        mode,
                        &mut local_disconnects,
                    )
                    .await;
                    let _ = reply.send(result);
                }
                Some(Command::Invite(peer, admission, mut reply)) => {
                    if reply.is_closed() || !admission() {
                        let _ = reply.send(Err(io::Error::new(io::ErrorKind::PermissionDenied, "Bluetooth admission revoked")));
                    } else if !trusted.read().unwrap().contains(&socket::to_wire(peer)) {
                        let _ = reply.send(Err(io::Error::new(io::ErrorKind::PermissionDenied, "peer is not bonded")));
                    } else if !invites.is_empty() {
                        let _ = reply.send(Err(io::Error::new(io::ErrorKind::WouldBlock, "Bluetooth invitation in progress")));
                    } else {
                        let callback = callback.clone();
                        let trusted = trusted.clone();
                        let active_links = active_links.clone();
                        invites.spawn(async move {
                            if reply.is_closed() || !admission() {
                                let _ = reply.send(Err(io::Error::new(io::ErrorKind::PermissionDenied, "Bluetooth admission revoked")));
                                return;
                            }
                            let attempt = ConnectAttemptGuard::new(BluetoothBackend::Kernel, Instant::now(), true);
                            let result = tokio::select! {
                                biased;
                                _ = reply.closed() => return,
                                result = transport::connect(local, peer, if phone { IAP_SERVER_UUID } else { IAP_CLIENT_UUID }, security_level(mode)) => result,
                            };
                            let conn = match result {
                                Ok(conn) => conn,
                                Err(err) => {
                                    attempt.finish(false);
                                    let _ = reply.send(Err(err));
                                    return;
                                }
                            };
                            // The RFCOMM link is connected; later admission/session refusal is not a connect failure.
                            attempt.finish(true);
                            if reply.is_closed() || !admission() || !trusted.read().unwrap().contains(&socket::to_wire(peer)) {
                                let _ = reply.send(Err(io::Error::new(io::ErrorKind::PermissionDenied, "Bluetooth admission or bond revoked")));
                                return;
                            }
                            let mut conn = conn;
                            conn.set_link_guard(Box::new(active_links.insert(socket::to_wire(peer))));
                            if !callback(conn) {
                                let _ = reply.send(Err(io::Error::new(io::ErrorKind::PermissionDenied, "Bluetooth session rejected")));
                                return;
                            }
                            let _ = reply.send(Ok(()));
                        });
                    }
                }
            },
            _ = invites.join_next(), if !invites.is_empty() => {}
            event = mgmt.event() => {
                let event = event?;
                let data = &event.data;
                match event.kind() {
                    MgmtEv::UserConfirmRequest => {
                        let started = Instant::now();
                        let typed = typed_event_address(data).ok_or_else(invalid)?;
                        if data.len() != 12 { return Err(invalid()); }
                        if typed[6] != 0 {
                            // LE pairing is unsupported, not a Classic owner fault.
                            pairing_reply_typed(mgmt, MgmtOp::UserConfirmNegReply, typed).await?;
                            continue;
                        }
                        let address = event_address(data).ok_or_else(invalid)?;
                        let request = Confirmation::parse(data).ok()
                            .and_then(|confirmation| policy.begin(confirmation, adapter, started));
                        if let Some((request, response)) = request {
                            pairing.store(request.clone());
                            pending = Some((request, response, address));
                            pairing_started = Some(started);
                        } else {
                            pairing_reply(mgmt, MgmtOp::UserConfirmNegReply, address).await?;
                            backend_metrics(BluetoothBackend::Kernel).record_pairing_without_latency(false);
                        }
                    }
                    MgmtEv::PinCodeRequest | MgmtEv::UserPasskeyRequest => {
                        let address = typed_event_address(data).ok_or_else(invalid)?;
                        let (op, length) = if event.kind() == MgmtEv::PinCodeRequest {
                            (MgmtOp::PinCodeNegReply, 8)
                        } else { (MgmtOp::UserPasskeyNegReply, 7) };
                        if data.len() != length { return Err(invalid()); }
                        pairing_reply_typed(mgmt, op, address).await?;
                        if address[6] == 0 {
                            backend_metrics(BluetoothBackend::Kernel).record_pairing_without_latency(false);
                        }
                    }
                    MgmtEv::NewLinkKey => {
                        let address = event_address(data.get(1..).ok_or_else(invalid)?).ok_or_else(invalid)?;
                        // A transient notification cannot replace a durable bond.
                        // Only an identical authenticated key may keep admission;
                        // a different or malformed key revokes runtime admission
                        // and disconnects without destroying the stored record.
                        if let Some(stored) = keys.get(&address).filter(|_| data.first() == Some(&0)) {
                            if bonds::Key::parse(&data[1..], mode.bond_mode()).ok().as_ref() != Some(stored) {
                                trusted.write().unwrap().remove(&address);
                                local_disconnects.mark(address);
                                match mgmt.command(MgmtOp::Disconnect, &addr_payload(address)).await {
                                    Ok(_) => {}
                                    Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                                        local_disconnects.clear(address);
                                    }
                                    Err(error) => {
                                        local_disconnects.clear(address);
                                        return Err(error);
                                    }
                                }
                            }
                            if policy.matches(address) {
                                policy.cancel();
                                pending = None;
                                if let Some(started) = pairing_started.take() {
                                    backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                                }
                            }
                            continue;
                        }
                        match policy.candidate(data, &keys, Instant::now()) {
                            Ok(key) => {
                                // Persist before admitting RFCOMM connections.
                                keys.insert(address, key);
                                store.write(mode.bond_mode(), &keys)?;
                                bonds.insert(address);
                                trusted.write().unwrap().insert(address);
                                close_pairing(mgmt).await?;
                                window_active = false;
                                window.store(false, Ordering::Release);
                                if let Some(started) = pairing_started.take() {
                                    backend_metrics(BluetoothBackend::Kernel).record_pairing(true, elapsed_ms(started));
                                }
                            }
                            Err(_) => {
                                let matched = policy.matches(address);
                                if matched {
                                    policy.cancel();
                                    pending = None;
                                }
                                forget(mgmt, store, &bonds, &mut keys, &trusted, address, mode, &mut local_disconnects).await?;
                                if matched {
                                    if let Some(started) = pairing_started.take() {
                                        backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                                    }
                                }
                            }
                        }
                    }
                    MgmtEv::DeviceUnpaired => {
                        let typed = typed_event_address(data).ok_or_else(invalid)?;
                        if data.len() != 7 { return Err(invalid()); }
                        if typed[6] != 0 { continue; }
                        let address = event_address(data).ok_or_else(invalid)?;
                        trusted.write().unwrap().remove(&address);
                        if keys.remove(&address).is_some() {
                            store.write(mode.bond_mode(), &keys)?;
                            bonds.remove(address);
                        }
                    }
                    MgmtEv::DeviceConnected => {
                        if let Some(address) = event_address(data) {
                            local_disconnects.clear(address);
                        }
                    }
                    MgmtEv::DeviceDisconnected => {
                        let reason = data.get(7).copied().unwrap_or(0);
                        if let Some(address) = event_address(data) {
                            let was_local = local_disconnects.take(address);
                            let was_active = active_links.remove(address);
                            if policy.matches(address) {
                                policy.cancel();
                                pending = None;
                                if let Some(started) = pairing_started.take() {
                                    backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                                }
                            }
                            if was_active && !was_local && reason != MGMT_DEV_DISCONN_LOCAL_HOST {
                                backend_metrics(BluetoothBackend::Kernel).record_drop();
                            }
                        }
                    }
                    MgmtEv::AuthFailed | MgmtEv::ConnectFailed => {
                        if event_address(data).is_some_and(|address| policy.matches(address)) {
                            policy.cancel();
                            pending = None;
                            if let Some(started) = pairing_started.take() {
                                backend_metrics(BluetoothBackend::Kernel).record_pairing(false, elapsed_ms(started));
                            }
                        }
                    }
                    MgmtEv::ControllerError | MgmtEv::IndexRemoved => return Err(io::Error::other("Bluetooth controller lost")),
                    MgmtEv::NewSettings if data.len() != 4 => return Err(invalid()),
                    MgmtEv::NewSettings if u32::from_le_bytes(data[..4].try_into().unwrap()) & mgmt::POWERED == 0 => {
                        if mgmt.info().await?.settings & mgmt::POWERED == 0 {
                            return Err(io::Error::other("Bluetooth controller powered off"));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::fd::OwnedFd,
        os::unix::{fs::DirBuilderExt, net::UnixDatagram as StdDatagram},
    };
    use tokio::{
        net::UnixDatagram,
        time::{sleep, timeout},
    };

    async fn packet(peer: &UnixDatagram, code: u16, payload: &[u8]) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&code.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        bytes.extend_from_slice(payload);
        peer.send(&bytes).await.unwrap();
    }

    async fn expect_command(peer: &UnixDatagram, op: MgmtOp, payload: &[u8]) {
        let mut bytes = [0; 1024];
        let n = timeout(Duration::from_secs(2), peer.recv(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u16::from_le_bytes(bytes[..2].try_into().unwrap()), op as u16);
        assert_eq!(&bytes[2..4], &1u16.to_le_bytes());
        assert_eq!(u16::from_le_bytes(bytes[4..6].try_into().unwrap()) as usize, n - 6);
        assert_eq!(&bytes[6..n], payload);
    }

    async fn complete(peer: &UnixDatagram, op: MgmtOp) {
        let [lo, hi] = (op as u16).to_le_bytes();
        packet(peer, 1, &[lo, hi, 0]).await;
    }

    async fn complete_address(peer: &UnixDatagram, op: MgmtOp, status: u8, address: &[u8]) {
        let [lo, hi] = (op as u16).to_le_bytes();
        let mut response = vec![lo, hi, status];
        response.extend_from_slice(address);
        packet(peer, 1, &response).await;
    }

    async fn info_complete(peer: &UnixDatagram, settings: u32) {
        let mut data = vec![4, 0, 0]; // ReadInfo command complete
        let mut info = [0; 17];
        info[0] = 1;
        info[13..17].copy_from_slice(&settings.to_le_bytes());
        data.extend_from_slice(&info);
        packet(peer, 1, &data).await;
    }

    #[test]
    fn typed_addresses_do_not_alias_classic_and_reject_malformed() {
        for kind in [0, 1, 2] {
            let address = [1, 2, 3, 4, 5, 6, kind];
            assert_eq!(typed_event_address(&address), Some(address));
            assert_eq!(event_address(&address).is_some(), kind == 0);
        }
        assert!(typed_event_address(&[1; 6]).is_none());
        assert!(typed_event_address(&[1, 2, 3, 4, 5, 6, 3]).is_none());
        assert!(typed_event_address(&[0; 7]).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cold_start_closes_bonding_without_invalid_discoverability_command() {
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let actor = tokio::spawn(async move { close_pairing(&mut mgmt).await.unwrap() });
        expect_command(&peer, MgmtOp::SetBondable, &[0]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::ReadInfo, &[]).await;
        info_complete(&peer, 0).await;
        timeout(Duration::from_secs(2), actor)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn disconnected_pairing_reply_is_benign_but_other_errors_propagate() {
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let address = [1; 6];
        let actor = tokio::spawn(async move {
            assert!(
                !pairing_reply(&mut mgmt, MgmtOp::UserConfirmReply, address)
                    .await
                    .unwrap()
            );
            assert!(
                pairing_reply(&mut mgmt, MgmtOp::UserConfirmNegReply, address)
                    .await
                    .is_err()
            );
        });
        for (op, status) in [(MgmtOp::UserConfirmReply, 2), (MgmtOp::UserConfirmNegReply, 0x0b)] {
            expect_command(&peer, op, &addr_payload(address)).await;
            let [lo, hi] = (op as u16).to_le_bytes();
            packet(&peer, 2, &[lo, hi, status]).await;
        }
        timeout(Duration::from_secs(2), actor)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn le_smp_failure_is_benign_only_for_negative_le_replies() {
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let cases = [
            (MgmtOp::UserConfirmNegReply, 1, 3, true),
            (MgmtOp::UserPasskeyNegReply, 2, 3, true),
            (MgmtOp::UserConfirmNegReply, 0, 3, false),
            (MgmtOp::UserConfirmReply, 1, 3, false),
            (MgmtOp::UserConfirmNegReply, 2, 0x0b, false),
            (MgmtOp::UserPasskeyNegReply, 1, 0x14, false),
        ];
        let actor = tokio::spawn(async move {
            for (op, kind, status, benign) in cases {
                let mut address = addr_payload([1; 6]);
                address[6] = kind;
                let result = pairing_reply_typed(&mut mgmt, op, address).await;
                if benign {
                    assert!(!result.unwrap());
                } else {
                    assert!(mgmt::failed_with_status(&result.unwrap_err(), op, MgmtStatus::from(status)));
                }
            }
            let mut address = addr_payload([1; 6]);
            address[6] = 2;
            // A malformed frame poisons the MGMT connection. Neither the
            // protocol error nor subsequent generic Other error is benign.
            let error = pairing_reply_typed(&mut mgmt, MgmtOp::UserConfirmNegReply, address)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let error = pairing_reply_typed(&mut mgmt, MgmtOp::UserConfirmNegReply, address)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert!(!mgmt::failed_with_status(&error, MgmtOp::UserConfirmNegReply, MgmtStatus::Failed));
        });
        for (op, kind, status, _) in cases {
            let mut address = addr_payload([1; 6]);
            address[6] = kind;
            expect_command(&peer, op, &address).await;
            complete_address(&peer, op, status, &address).await;
        }
        let mut address = addr_payload([1; 6]);
        address[6] = 2;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &address).await;
        peer.send(&[1, 0, 1]).await.unwrap();
        timeout(Duration::from_secs(2), actor)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn owner_requires_local_confirmation_and_persists_before_admission() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-test-{}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let store = Store::open(&dir, mac).unwrap();
        let bonds = BondSnapshot::from_keys(&Keys::new());
        let links = ActiveLinks::new();
        let pairing = PairingStore::default();
        let trusted: Trusted = Arc::default();
        let window = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: mac,
            window: window.clone(),
            mode: PairingMode::NumericComparison,
            bonds: bonds.clone(),
            links: links.clone(),
        };
        let trusted_copy = trusted.clone();
        let actor = tokio::spawn(async move {
            run(
                &mut mgmt,
                &store,
                bonds,
                Keys::new(),
                trusted_copy,
                pairing,
                "hci1",
                mac,
                false,
                PairingMode::NumericComparison,
                Arc::new(|_| panic!("no radio transport expected")),
                rx,
                window,
                links,
            )
            .await
            .unwrap();
        });

        let address = [8, 7, 6, 5, 4, 3];
        let mut confirmation = addr_payload(address).to_vec();
        confirmation.push(0);
        confirmation.extend_from_slice(&123456u32.to_le_bytes());
        // Closed window: no local request, negative reply only.
        packet(&peer, 0x000f, &confirmation).await;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmNegReply).await;
        assert!(handle.pending_pairing().is_none());

        handle.try_open_pairing().unwrap();
        expect_command(&peer, MgmtOp::SetIoCapability, &[1]).await;
        complete(&peer, MgmtOp::SetIoCapability).await;
        expect_command(&peer, MgmtOp::SetBondable, &[1]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[1, 120, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;

        let mut just_works = confirmation.clone();
        just_works[7] = 1;
        packet(&peer, 0x000f, &just_works).await;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmNegReply).await;
        assert!(handle.pending_pairing().is_none());

        packet(&peer, 0x000f, &confirmation).await;
        let request = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = handle.pending_pairing() {
                    break request;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(request.passkey, 123456);
        assert!(trusted.read().unwrap().is_empty());
        // Both LE address types can legitimately arrive on a dual-mode
        // adapter. Reject with the original type and preserve Classic SSP.
        for kind in [1, 2] {
            let mut le = confirmation.clone();
            le[6] = kind;
            packet(&peer, 0x000f, &le).await;
            expect_command(&peer, MgmtOp::UserConfirmNegReply, &le[..7]).await;
            // A live LE ACL with vanished SMP returns Failed, not
            // NotConnected; the Classic confirmation must remain pending.
            complete_address(&peer, MgmtOp::UserConfirmNegReply, 3, &le[..7]).await;
            packet(&peer, 0x0010, &le[..7]).await;
            expect_command(&peer, MgmtOp::UserPasskeyNegReply, &le[..7]).await;
            complete_address(&peer, MgmtOp::UserPasskeyNegReply, 3, &le[..7]).await;
        }
        assert!(handle.resolve_pairing(&request, true));
        expect_command(&peer, MgmtOp::UserConfirmReply, &addr_payload(address)).await;

        // Kernel may emit the new key before the command-complete event.
        let mut key = [0; 26];
        key[0] = 1;
        key[1..7].copy_from_slice(&address);
        key[8] = 8;
        key[9..25].fill(0x42);
        packet(&peer, 0x0009, &key).await;
        assert!(trusted.read().unwrap().is_empty());
        complete(&peer, MgmtOp::UserConfirmReply).await;
        expect_command(&peer, MgmtOp::SetBondable, &[0]).await;
        assert!(trusted.read().unwrap().contains(&address));
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::ReadInfo, &[]).await;
        info_complete(&peer, mgmt::POWERED | mgmt::CONNECTABLE | mgmt::DISCOVERABLE).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[0, 0, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;

        timeout(Duration::from_secs(2), async {
            loop {
                if backend_metrics(BluetoothBackend::Kernel)
                    .snapshot()
                    .pairing_successes
                    > kernel_before.pairing_successes
                {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(kernel.pairing_attempts, kernel_before.pairing_attempts + 3);
        assert_eq!(kernel.pairing_successes, kernel_before.pairing_successes + 1);
        assert_eq!(kernel.pairing_failures, kernel_before.pairing_failures + 2);
        assert_eq!(kernel.pairing_latency_ms.count, kernel_before.pairing_latency_ms.count + 1);
        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);

        // A revoked registration or abandoned caller cannot start paging.
        let peer_mac = socket::from_wire(address);
        assert_eq!(
            handle
                .invite_admitted(peer_mac, Arc::new(|| false))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let (reply, rejected) = oneshot::channel();
        handle
            .tx
            .send(Command::Invite(peer_mac, Arc::new(|| false), reply))
            .await
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), rejected)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let (reply, abandoned) = oneshot::channel();
        drop(abandoned);
        handle
            .tx
            .send(Command::Invite(
                peer_mac,
                Arc::new(|| panic!("abandoned invitation must not be dispatched")),
                reply,
            ))
            .await
            .unwrap();

        // Unpairing an LE identity with the same address must not delete
        // the Classic bond or terminate the owner.
        for kind in [1, 2] {
            let mut le = addr_payload(address);
            le[6] = kind;
            packet(&peer, 0x0016, &le).await;
        }
        // A subsequent command acts as a barrier for the queued LE events.
        packet(&peer, 0x000f, &confirmation).await;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        assert!(trusted.read().unwrap().contains(&address));
        complete(&peer, MgmtOp::UserConfirmNegReply).await;

        // An identical transient key preserves the durable bond; a different
        // transient key must never gain admission or erase the saved bond.
        key[0] = 0;
        packet(&peer, 0x0009, &key).await;
        packet(&peer, 0x000f, &confirmation).await;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        assert!(trusted.read().unwrap().contains(&address));
        complete(&peer, MgmtOp::UserConfirmNegReply).await;
        key[9] ^= 1;
        packet(&peer, 0x0009, &key).await;
        expect_command(&peer, MgmtOp::Disconnect, &addr_payload(address)).await;
        assert!(!trusted.read().unwrap().contains(&address));
        complete(&peer, MgmtOp::Disconnect).await;
        drop(handle);
        timeout(Duration::from_secs(2), actor)
            .await
            .unwrap()
            .unwrap();
        let store = Store::open(&dir, mac).unwrap();
        assert!(store.read(BondMode::NumericComparison).unwrap().contains_key(&address));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn just_works_mode_requires_explicit_consent_and_isolates_keys() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-jw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let store = Store::open(&dir, mac).unwrap();
        let bonds = BondSnapshot::from_keys(&Keys::new());
        let links = ActiveLinks::new();
        let pairing = PairingStore::default();
        let trusted: Trusted = Arc::default();
        let window = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: mac,
            window: window.clone(),
            mode: PairingMode::JustWorks,
            bonds: bonds.clone(),
            links: links.clone(),
        };
        let trusted_copy = trusted.clone();
        let actor = tokio::spawn(async move {
            run(
                &mut mgmt,
                &store,
                bonds,
                Keys::new(),
                trusted_copy,
                pairing,
                "hci1",
                mac,
                false,
                PairingMode::JustWorks,
                Arc::new(|_| panic!("no radio transport expected")),
                rx,
                window,
                links,
            )
            .await
            .unwrap();
        });

        let address = [9, 8, 7, 6, 5, 4];
        // Just Works confirm_hint=1, value=0; closed window => negative reply
        let mut jw_confirm = addr_payload(address).to_vec();
        jw_confirm.push(1); // confirm_hint
        jw_confirm.extend_from_slice(&0u32.to_le_bytes());
        packet(&peer, 0x000f, &jw_confirm).await;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmNegReply).await;

        // Open Just Works window: DisplayYesNo preserves kernel confirm_hint=1
        // consent prompts; NoInputNoOutput would auto-accept without MGMT confirm.
        handle.try_open_just_works_pairing().unwrap();
        expect_command(&peer, MgmtOp::SetIoCapability, &[1]).await;
        complete(&peer, MgmtOp::SetIoCapability).await;
        expect_command(&peer, MgmtOp::SetBondable, &[1]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[1, 120, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;

        // Missing confirm event: kernel auto-accept path must not admit a key.
        // If no MGMT UserConfirmRequest was received/consented, reject NewLinkKey.
        let mut rogue_key = [0; 26];
        rogue_key[0] = 1;
        rogue_key[1..7].copy_from_slice(&address);
        rogue_key[8] = 7;
        rogue_key[9..25].fill(0x11);
        packet(&peer, 0x0009, &rogue_key).await;
        expect_command(&peer, MgmtOp::UnpairDevice, &{
            let mut p = addr_payload(address).to_vec();
            p.push(1);
            p
        })
        .await;
        complete(&peer, MgmtOp::UnpairDevice).await;
        assert!(!trusted.read().unwrap().contains(&address));

        // Numeric-comparison confirm_hint=0 rejected in Just Works window
        let mut numeric = addr_payload(address).to_vec();
        numeric.push(0);
        numeric.extend_from_slice(&123456u32.to_le_bytes());
        packet(&peer, 0x000f, &numeric).await;
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmNegReply).await;

        // Just Works request requires explicit local consent
        packet(&peer, 0x000f, &jw_confirm).await;
        let request = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = handle.pending_pairing() {
                    break request;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(request.is_just_works());
        assert_eq!(request.passkey, 0);
        assert!(handle.resolve_pairing(&request, true));
        expect_command(&peer, MgmtOp::UserConfirmReply, &addr_payload(address)).await;

        // Wrong key type (authenticated 0x08) rejected, key not persisted
        let mut bad_key = [0; 26];
        bad_key[0] = 1;
        bad_key[1..7].copy_from_slice(&address);
        bad_key[8] = 8;
        bad_key[9..25].fill(0x42);
        packet(&peer, 0x0009, &bad_key).await;
        complete(&peer, MgmtOp::UserConfirmReply).await;
        // Rejection leads to forget/unpair
        expect_command(&peer, MgmtOp::UnpairDevice, &{
            let mut p = addr_payload(address).to_vec();
            p.push(1);
            p
        }).await;
        complete(&peer, MgmtOp::UnpairDevice).await;
        assert!(!trusted.read().unwrap().contains(&address));

        // Window remains open after a rejected key; reopening is a no-op.
        handle.try_open_just_works_pairing().unwrap();
        packet(&peer, 0x000f, &jw_confirm).await;
        let request = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = handle.pending_pairing() {
                    break request;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(handle.resolve_pairing(&request, true));
        expect_command(&peer, MgmtOp::UserConfirmReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmReply).await;
        let mut jw_key = [0; 26];
        jw_key[0] = 1;
        jw_key[1..7].copy_from_slice(&address);
        jw_key[8] = 7; // unauthenticated P-256
        jw_key[9..25].fill(0x24);
        packet(&peer, 0x0009, &jw_key).await;
        expect_command(&peer, MgmtOp::SetBondable, &[0]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::ReadInfo, &[]).await;
        info_complete(&peer, mgmt::POWERED | mgmt::CONNECTABLE | mgmt::DISCOVERABLE).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[0, 0, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;
        assert!(trusted.read().unwrap().contains(&address));

        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        let store = Store::open(&dir, mac).unwrap();
        assert!(store.read(BondMode::JustWorks).unwrap().contains_key(&address));
        assert!(store.read(BondMode::NumericComparison).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn just_works_mode_uses_encrypted_medium_security_and_consent_preserving_io_cap() {
        assert_eq!(io_capability(PairingMode::NumericComparison), 1);
        // Just Works must not use NoInputNoOutput: Linux auto-accepts that path
        // without MGMT UserConfirmRequest, so userspace cannot record explicit
        // local consent before admitting a link key.
        assert_eq!(io_capability(PairingMode::JustWorks), 1);
        assert_eq!(security_level(PairingMode::NumericComparison), socket::BT_SECURITY_HIGH);
        assert_eq!(security_level(PairingMode::JustWorks), socket::BT_SECURITY_MEDIUM);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn persisted_just_works_key_reconnects_in_just_works_mode() {
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let _peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-jw-reconnect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let address = [7, 7, 7, 7, 7, 7];
        let store = Store::open(&dir, mac).unwrap();
        let mut key_bytes = [0u8; 25];
        key_bytes[0..6].copy_from_slice(&address);
        key_bytes[6] = 0;
        key_bytes[7] = 7; // unauthenticated P-256
        key_bytes[8..24].fill(0x33);
        let key = bonds::Key::parse(&key_bytes, BondMode::JustWorks).unwrap();
        let keys = Keys::from([(address, key)]);
        store.write(BondMode::JustWorks, &keys).unwrap();

        let pairing = PairingStore::default();
        let trusted: Trusted = Arc::new(RwLock::new(keys.keys().copied().collect()));
        let bonds = BondSnapshot::from_keys(&keys);
        let links = ActiveLinks::new();
        let window = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: mac,
            window: window.clone(),
            mode: PairingMode::JustWorks,
            bonds: bonds.clone(),
            links: links.clone(),
        };
        let trusted_copy = trusted.clone();
        let actor = tokio::spawn(async move {
            run(
                &mut mgmt,
                &store,
                bonds,
                keys,
                trusted_copy,
                pairing,
                "hci1",
                mac,
                false,
                PairingMode::JustWorks,
                Arc::new(|_| panic!("no radio transport expected")),
                rx,
                window,
                links,
            )
            .await
            .unwrap();
        });
        assert!(trusted.read().unwrap().contains(&address));
        assert!(!handle.pairing_open());
        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn kernel_invite_refusal_is_not_counted_as_connect_failure() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (tx, _rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: PairingStore::default(),
            address: MacAddr6::new(1, 2, 3, 4, 5, 6),
            window: Arc::new(AtomicBool::new(false)),
            mode: PairingMode::NumericComparison,
            bonds: BondSnapshot::from_keys(&Keys::new()),
            links: ActiveLinks::new(),
        };
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();

        let err = handle
            .invite_admitted(MacAddr6::new(7, 7, 7, 7, 7, 7), Arc::new(|| false))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        assert_eq!(backend_metrics(BluetoothBackend::Kernel).snapshot(), kernel_before);
        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);
    }

    fn start_metrics_run(
        tag: &str,
    ) -> (
        UnixDatagram,
        ControllerHandle,
        tokio::task::JoinHandle<()>,
        std::path::PathBuf,
        ActiveLinks,
    ) {
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let store = Store::open(&dir, mac).unwrap();
        let bonds = BondSnapshot::from_keys(&Keys::new());
        let active_links = ActiveLinks::new();
        let pairing = PairingStore::default();
        let trusted: Trusted = Arc::default();
        let window = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: mac,
            window: window.clone(),
            mode: PairingMode::NumericComparison,
            bonds: bonds.clone(),
            links: active_links.clone(),
        };
        let run_links = active_links.clone();
        let actor = tokio::spawn(async move {
            run(
                &mut mgmt,
                &store,
                bonds,
                Keys::new(),
                trusted,
                pairing,
                "hci1",
                mac,
                false,
                PairingMode::NumericComparison,
                Arc::new(|_| panic!("no radio transport expected")),
                rx,
                window,
                run_links,
            )
            .await
            .unwrap();
        });
        (peer, handle, actor, dir, active_links)
    }

    async fn barrier_closed_confirmation(peer: &UnixDatagram, address: [u8; 6]) {
        let mut confirmation = addr_payload(address).to_vec();
        confirmation.push(0);
        confirmation.extend_from_slice(&123456u32.to_le_bytes());
        packet(peer, 0x000f, &confirmation).await;
        expect_command(peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        complete(peer, MgmtOp::UserConfirmNegReply).await;
    }

    async fn barrier_disconnect(peer: &UnixDatagram, handle: &ControllerHandle, address: [u8; 6]) {
        let mac = socket::from_wire(address);
        let handle = handle.clone();
        let task = tokio::spawn(async move { handle.disconnect(mac).await });
        expect_command(peer, MgmtOp::Disconnect, &addr_payload(address)).await;
        complete(peer, MgmtOp::Disconnect).await;
        task.await.unwrap().unwrap();
    }

    async fn disconnect_event(peer: &UnixDatagram, address: [u8; 6], reason: u8) {
        let mut payload = addr_payload(address).to_vec();
        payload.push(reason);
        packet(peer, 0x000c, &payload).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kernel_disconnect_state_machine_counts_only_unexpected_active_drops() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (peer, handle, actor, dir, active_links) = start_metrics_run("disconnect-metrics");
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();

        let remote = [8, 7, 6, 5, 4, 3];
        let locally_disconnected = [8, 7, 6, 5, 4, 4];
        let local_reason = [8, 7, 6, 5, 4, 5];
        let inactive = [8, 7, 6, 5, 4, 6];

        // Active link closed by peer with REMOTE reason: one unexpected drop.
        let _remote_guard = active_links.insert(remote);
        disconnect_event(&peer, remote, 0x03).await;

        // Active link with local-intent marker (Command::Disconnect): not a drop.
        let _local_guard = active_links.insert(locally_disconnected);
        let handle_for_disconnect = handle.clone();
        let disconnect_peer = socket::from_wire(locally_disconnected);
        let disconnect = tokio::spawn(async move { handle_for_disconnect.disconnect(disconnect_peer).await });
        expect_command(&peer, MgmtOp::Disconnect, &addr_payload(locally_disconnected)).await;
        complete(&peer, MgmtOp::Disconnect).await;
        disconnect.await.unwrap().unwrap();
        disconnect_event(&peer, locally_disconnected, 0x03).await;

        // Active link with LOCAL_HOST reason: not a drop.
        let _local_reason_guard = active_links.insert(local_reason);
        disconnect_event(&peer, local_reason, MGMT_DEV_DISCONN_LOCAL_HOST).await;

        // SDP-only/inactive link teardown: not a drop.
        disconnect_event(&peer, inactive, 0x03).await;

        // Barrier ensures all preceding events were processed.
        barrier_disconnect(&peer, &handle, inactive).await;

        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(kernel.unexpected_drops, kernel_before.unexpected_drops + 1);
        assert_eq!(kernel.pairing_attempts, kernel_before.pairing_attempts);
        assert_eq!(kernel.pairing_failures, kernel_before.pairing_failures);
        assert_eq!(kernel.pairing_latency_ms.count, kernel_before.pairing_latency_ms.count);
        assert_eq!(kernel.connect_attempts, kernel_before.connect_attempts);
        assert_eq!(kernel.reconnect_attempts, kernel_before.reconnect_attempts);
        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);

        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kernel_pairing_failure_records_once_without_phantom_key_failures() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (peer, handle, actor, dir, _active_links) = start_metrics_run("pairing-metrics");
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let address = [8, 7, 6, 5, 4, 3];

        // Closed-window confirmation and an unsolicited key with no pairing in
        // progress must not create a 0 ms pairing failure.
        barrier_closed_confirmation(&peer, address).await;
        let mut unsolicited_key = [0u8; 26];
        unsolicited_key[0] = 1;
        unsolicited_key[1..7].copy_from_slice(&address);
        unsolicited_key[8] = 8;
        unsolicited_key[9..25].fill(0x42);
        packet(&peer, 0x0009, &unsolicited_key).await;
        let mut forget_payload = addr_payload(address).to_vec();
        forget_payload.push(1);
        expect_command(&peer, MgmtOp::UnpairDevice, &forget_payload).await;
        complete(&peer, MgmtOp::UnpairDevice).await;
        let barrier_peer = socket::from_wire([9, 9, 9, 9, 9, 9]);
        let handle_barrier = handle.clone();
        let barrier = tokio::spawn(async move { handle_barrier.disconnect(barrier_peer).await });
        expect_command(&peer, MgmtOp::Disconnect, &addr_payload([9, 9, 9, 9, 9, 9])).await;
        complete(&peer, MgmtOp::Disconnect).await;
        barrier.await.unwrap().unwrap();
        let after_refusals = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(after_refusals.pairing_attempts, kernel_before.pairing_attempts + 1);
        assert_eq!(after_refusals.pairing_failures, kernel_before.pairing_failures + 1);
        assert_eq!(after_refusals.pairing_latency_ms.count, kernel_before.pairing_latency_ms.count);

        // Active attempted pairing rejected once; a late key for the same peer
        // must not record a second failure.
        handle.try_open_pairing().unwrap();
        expect_command(&peer, MgmtOp::SetIoCapability, &[1]).await;
        complete(&peer, MgmtOp::SetIoCapability).await;
        expect_command(&peer, MgmtOp::SetBondable, &[1]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[1, 120, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;

        let mut confirmation = addr_payload(address).to_vec();
        confirmation.push(0);
        confirmation.extend_from_slice(&123456u32.to_le_bytes());
        packet(&peer, 0x000f, &confirmation).await;
        let request = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = handle.pending_pairing() {
                    break request;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(handle.resolve_pairing(&request, false));
        expect_command(&peer, MgmtOp::UserConfirmNegReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmNegReply).await;

        packet(&peer, 0x0009, &unsolicited_key).await;
        expect_command(&peer, MgmtOp::UnpairDevice, &forget_payload).await;
        complete(&peer, MgmtOp::UnpairDevice).await;
        let handle_barrier = handle.clone();
        let barrier = tokio::spawn(async move { handle_barrier.disconnect(barrier_peer).await });
        expect_command(&peer, MgmtOp::Disconnect, &addr_payload([9, 9, 9, 9, 9, 9])).await;
        complete(&peer, MgmtOp::Disconnect).await;
        barrier.await.unwrap().unwrap();

        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(kernel.pairing_attempts, kernel_before.pairing_attempts + 2);
        assert_eq!(kernel.pairing_failures, kernel_before.pairing_failures + 2);
        assert_eq!(kernel.pairing_successes, kernel_before.pairing_successes);
        assert_eq!(kernel.pairing_latency_ms.count, kernel_before.pairing_latency_ms.count + 1);
        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);

        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kernel_session_end_removes_active_link_before_disconnect_event() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (peer, handle, actor, dir, active_links) = start_metrics_run("session-end");
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let remote = [8, 7, 6, 5, 4, 7];

        // The connection owns the active-link guard; ending the iAP2 session
        // before the ACL disconnects must remove the entry.
        let guard = active_links.insert(remote);
        let (socket, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut conn = IapConnection::new(
            false,
            OwnedFd::from(socket),
            socket::from_wire(remote),
            MacAddr6::new(1, 2, 3, 4, 5, 6),
        );
        conn.set_link_guard(Box::new(guard));
        drop(conn);
        disconnect_event(&peer, remote, 0x03).await;

        // Generation safety: dropping an old guard after a reconnect must not
        // remove the new active link.
        let reconnected = [8, 7, 6, 5, 4, 8];
        let old_guard = active_links.insert(reconnected);
        let new_guard = active_links.insert(reconnected);
        drop(old_guard);
        disconnect_event(&peer, reconnected, 0x03).await;

        barrier_disconnect(&peer, &handle, [8, 7, 6, 5, 4, 9]).await;
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(kernel.unexpected_drops, kernel_before.unexpected_drops + 1);
        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);
        drop(new_guard);

        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kernel_bond_snapshot_lists_while_store_lock_is_held() {
        let dir = std::env::temp_dir().join(format!("catplay-controller-bonds-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let adapter = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let store = Store::open(&dir, adapter).unwrap();
        let address = [8, 7, 6, 5, 4, 3];
        let mut key_bytes = [0u8; 25];
        key_bytes[..6].copy_from_slice(&address);
        key_bytes[6] = 0;
        key_bytes[7] = 8;
        key_bytes[8..24].fill(0x42);
        let key = bonds::Key::parse(&key_bytes, BondMode::NumericComparison).unwrap();
        let keys = Keys::from([(address, key)]);
        store.write(BondMode::NumericComparison, &keys).unwrap();
        let bonds = BondSnapshot::from_keys(&keys);
        let links = ActiveLinks::new();
        let (tx, _rx) = mpsc::channel(1);
        let handle = ControllerHandle {
            tx,
            pairing: PairingStore::default(),
            address: adapter,
            window: Arc::new(AtomicBool::new(false)),
            mode: PairingMode::NumericComparison,
            bonds: bonds.clone(),
            links: links.clone(),
        };
        let owner_name = format!("hci-bonds-lock-{}", std::process::id());
        crate::backend::register_kernel_owner(&owner_name, handle.clone()).unwrap();
        // The exclusive directory lock remains held by `store` throughout.
        assert!(Store::open(&dir, adapter).is_err());

        let listed = crate::backend::paired_devices_with_backend(BluetoothBackend::Kernel, &owner_name)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].addr.to_string(), "03:04:05:06:07:08");
        assert!(listed[0].name.is_none());
        assert!(!listed[0].connected);
        assert!(!format!("{:?}", listed[0]).contains("03:04"), "address must not appear in Debug");

        let guard = links.insert(address);
        assert!(handle.paired_devices()[0].connected);
        drop(guard);
        assert!(!handle.paired_devices()[0].connected);

        let empty = BondSnapshot::from_keys(&Keys::new());
        assert!(empty.list(&links).is_empty());
        assert!(Store::open(&dir, adapter).is_err());
        drop(handle);
        drop(_rx);
        assert!(crate::backend::kernel_owner(&owner_name).is_none());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kernel_bond_snapshot_tracks_controller_add_and_forget() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-bonds-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let store = Store::open(&dir, mac).unwrap();
        let bonds = BondSnapshot::from_keys(&Keys::new());
        let links = ActiveLinks::new();
        let pairing = PairingStore::default();
        let trusted: Trusted = Arc::default();
        let window = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: mac,
            window: window.clone(),
            mode: PairingMode::NumericComparison,
            bonds: bonds.clone(),
            links: links.clone(),
        };
        let actor = tokio::spawn(async move {
            run(
                &mut mgmt,
                &store,
                bonds,
                Keys::new(),
                trusted,
                pairing,
                "hci1",
                mac,
                false,
                PairingMode::NumericComparison,
                Arc::new(|_| panic!("no radio transport expected")),
                rx,
                window,
                links,
            )
            .await
            .unwrap();
        });
        assert!(handle.paired_devices().is_empty());

        handle.try_open_pairing().unwrap();
        expect_command(&peer, MgmtOp::SetIoCapability, &[1]).await;
        complete(&peer, MgmtOp::SetIoCapability).await;
        expect_command(&peer, MgmtOp::SetBondable, &[1]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[1, 120, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;

        let address = [9, 8, 7, 6, 5, 4];
        let mut confirmation = addr_payload(address).to_vec();
        confirmation.push(0);
        confirmation.extend_from_slice(&123456u32.to_le_bytes());
        packet(&peer, 0x000f, &confirmation).await;
        let request = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(request) = handle.pending_pairing() {
                    break request;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(handle.resolve_pairing(&request, true));
        expect_command(&peer, MgmtOp::UserConfirmReply, &addr_payload(address)).await;
        complete(&peer, MgmtOp::UserConfirmReply).await;

        let mut key = [0; 26];
        key[0] = 1;
        key[1..7].copy_from_slice(&address);
        key[8] = 8;
        key[9..25].fill(0x42);
        packet(&peer, 0x0009, &key).await;
        expect_command(&peer, MgmtOp::SetBondable, &[0]).await;
        complete(&peer, MgmtOp::SetBondable).await;
        expect_command(&peer, MgmtOp::ReadInfo, &[]).await;
        info_complete(&peer, mgmt::POWERED | mgmt::CONNECTABLE | mgmt::DISCOVERABLE).await;
        expect_command(&peer, MgmtOp::SetDiscoverable, &[0, 0, 0]).await;
        complete(&peer, MgmtOp::SetDiscoverable).await;

        let listed = handle.paired_devices();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].addr.to_string(), "04:05:06:07:08:09");
        assert!(Store::open(&dir, MacAddr6::new(1, 2, 3, 4, 5, 6)).is_err());

        // A classic DeviceUnpaired event removes the durable bond from both
        // the snapshot and the store.
        packet(&peer, 0x0016, &addr_payload(address)).await;
        barrier_disconnect(&peer, &handle, [1, 1, 1, 1, 1, 1]).await;
        assert!(handle.paired_devices().is_empty());
        assert!(Store::open(&dir, MacAddr6::new(1, 2, 3, 4, 5, 6)).is_err());

        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        let store = Store::open(&dir, mac).unwrap();
        assert!(store.read(BondMode::NumericComparison).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn bond_key(address: [u8; 6]) -> bonds::Key {
        let mut key_bytes = [0u8; 25];
        key_bytes[..6].copy_from_slice(&address);
        key_bytes[6] = 0;
        key_bytes[7] = 8;
        key_bytes[8..24].fill(0x42);
        bonds::Key::parse(&key_bytes, BondMode::NumericComparison).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forget_removes_bond_from_non_empty_snapshot() {
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-forget-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let adapter = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let address = [8, 7, 6, 5, 4, 3];
        let store = Store::open(&dir, adapter).unwrap();
        let keys = Keys::from([(address, bond_key(address))]);
        store.write(BondMode::NumericComparison, &keys).unwrap();
        let bonds = BondSnapshot::from_keys(&keys);
        let mut run_keys = keys.clone();
        let trusted: Trusted = Arc::new(RwLock::new(keys.keys().copied().collect()));
        let mut local_disconnects = LocalDisconnects::new();
        let mut expected = addr_payload(address).to_vec();
        expected.push(1);

        let (result, ()) = tokio::join!(
            forget(
                &mut mgmt,
                &store,
                &bonds,
                &mut run_keys,
                &trusted,
                address,
                PairingMode::NumericComparison,
                &mut local_disconnects,
            ),
            async {
                expect_command(&peer, MgmtOp::UnpairDevice, &expected).await;
                complete(&peer, MgmtOp::UnpairDevice).await;
            }
        );
        result.unwrap();
        assert!(bonds.list(&ActiveLinks::new()).is_empty());
        assert!(run_keys.is_empty());
        assert!(!trusted.read().unwrap().contains(&address));
        assert!(store.read(BondMode::NumericComparison).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_store_write_leaves_snapshot_unchanged() {
        let (local, _remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-forget-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let adapter = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let address = [8, 7, 6, 5, 4, 3];
        let store = Store::open(&dir, adapter).unwrap();
        let keys = Keys::from([(address, bond_key(address))]);
        store.write(BondMode::NumericComparison, &keys).unwrap();
        let bonds = BondSnapshot::from_keys(&keys);
        let mut run_keys = keys.clone();
        let trusted: Trusted = Arc::new(RwLock::new(keys.keys().copied().collect()));
        let mut local_disconnects = LocalDisconnects::new();

        // A directory at the temporary store path makes the atomic write fail
        // before any bond is removed from memory.
        std::fs::create_dir(dir.join("010203040506.keys.tmp")).unwrap();
        let result = forget(
            &mut mgmt,
            &store,
            &bonds,
            &mut run_keys,
            &trusted,
            address,
            PairingMode::NumericComparison,
            &mut local_disconnects,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(bonds.list(&ActiveLinks::new()).len(), 1);
        assert!(run_keys.contains_key(&address));
        assert!(trusted.read().unwrap().contains(&address));
        assert!(store.read(BondMode::NumericComparison).unwrap().contains_key(&address));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn controller_forget_command_removes_bond_and_unpairs() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (local, remote) = StdDatagram::pair().unwrap();
        local.set_nonblocking(true).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = UnixDatagram::from_std(remote).unwrap();
        let mut mgmt = Management::from_test_fd(1, OwnedFd::from(local)).unwrap();
        let dir = std::env::temp_dir().join(format!("catplay-controller-forget-command-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        let address = [8, 7, 6, 5, 4, 3];
        let store = Store::open(&dir, mac).unwrap();
        let keys = Keys::from([(address, bond_key(address))]);
        store.write(BondMode::NumericComparison, &keys).unwrap();
        let bonds = BondSnapshot::from_keys(&keys);
        let links = ActiveLinks::new();
        let pairing = PairingStore::default();
        let trusted: Trusted = Arc::new(RwLock::new(keys.keys().copied().collect()));
        let window = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(8);
        let handle = ControllerHandle {
            tx,
            pairing: pairing.clone(),
            address: mac,
            window: window.clone(),
            mode: PairingMode::NumericComparison,
            bonds: bonds.clone(),
            links: links.clone(),
        };
        let actor = tokio::spawn(async move {
            run(
                &mut mgmt,
                &store,
                bonds,
                keys,
                trusted,
                pairing,
                "hci1",
                mac,
                false,
                PairingMode::NumericComparison,
                Arc::new(|_| panic!("no radio transport expected")),
                rx,
                window,
                links,
            )
            .await
            .unwrap();
        });
        assert_eq!(handle.paired_devices().len(), 1);
        let mut expected = addr_payload(address).to_vec();
        expected.push(1);
        let forgetter = handle.clone();
        let target = socket::from_wire(address);
        let (result, ()) = tokio::join!(
            forgetter.forget(target),
            async {
                expect_command(&peer, MgmtOp::UnpairDevice, &expected).await;
                complete(&peer, MgmtOp::UnpairDevice).await;
            }
        );
        result.unwrap();
        assert!(handle.paired_devices().is_empty());

        drop(forgetter);
        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        let store = Store::open(&dir, mac).unwrap();
        assert!(store.read(BondMode::NumericComparison).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kernel_refused_second_connection_preserves_live_active_link() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let (peer, handle, actor, dir, active_links) = start_metrics_run("second-refused");
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let live_peer = [8, 7, 6, 5, 4, 10];

        let live_guard = active_links.insert(live_peer);
        let (socket, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut refused = IapConnection::new(
            false,
            OwnedFd::from(socket),
            socket::from_wire(live_peer),
            MacAddr6::new(1, 2, 3, 4, 5, 6),
        );
        refused.set_link_guard(Box::new(active_links.insert(live_peer)));
        drop(refused);

        disconnect_event(&peer, live_peer, 0x03).await;
        barrier_disconnect(&peer, &handle, [8, 7, 6, 5, 4, 11]).await;
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(kernel.unexpected_drops, kernel_before.unexpected_drops + 1);
        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);
        drop(live_guard);

        drop(handle);
        timeout(Duration::from_secs(2), actor).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
