use dbus::arg::{OwnedFd as DbusOwnedFd, RefArg};
use dbus_crossroads::Crossroads;
use log::debug;
use macaddr::MacAddr6;
use std::{
    any::Any,
    collections::HashMap,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    BluetoothBackend, IAP_CLIENT_UUID, IAP_SERVER_UUID, backend_metrics, bluez_parse_path, get_rfcomm_local_mac, get_rfcomm_peer_mac,
};

const LOCAL_DISCONNECT_GRACE: Duration = Duration::from_secs(15);

struct TrackedLink {
    peer: MacAddr6,
    local_disconnect_until: Option<Instant>,
}

struct BluezLinkTracker {
    next_id: u64,
    links: HashMap<u64, TrackedLink>,
    peer_latest: HashMap<MacAddr6, u64>,
}

impl BluezLinkTracker {
    fn new() -> Self {
        Self {
            next_id: 0,
            links: HashMap::new(),
            peer_latest: HashMap::new(),
        }
    }

    fn register(&mut self, peer: MacAddr6) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.links.insert(id, TrackedLink { peer, local_disconnect_until: None });
        self.peer_latest.insert(peer, id);
        id
    }

    fn mark_local(&mut self, peer: MacAddr6) -> Option<u64> {
        let id = *self.peer_latest.get(&peer)?;
        let link = self.links.get_mut(&id)?;
        link.local_disconnect_until = Some(Instant::now() + LOCAL_DISCONNECT_GRACE);
        Some(id)
    }

    fn clear_local(&mut self, peer: MacAddr6, id: u64) {
        if self.peer_latest.get(&peer) == Some(&id) {
            if let Some(link) = self.links.get_mut(&id) {
                link.local_disconnect_until = None;
            }
        }
    }

    fn finish(&mut self, id: u64, observed_closed: bool) -> bool {
        let Some(link) = self.links.remove(&id) else {
            return false;
        };
        if self.peer_latest.get(&link.peer) == Some(&id) {
            self.peer_latest.remove(&link.peer);
        }
        let locally_requested = link.local_disconnect_until.is_some_and(|deadline| Instant::now() <= deadline);
        observed_closed && !locally_requested
    }
}

static BLUEZ_LINKS: OnceLock<Mutex<BluezLinkTracker>> = OnceLock::new();

fn tracker_lock() -> MutexGuard<'static, BluezLinkTracker> {
    BLUEZ_LINKS
        .get_or_init(|| Mutex::new(BluezLinkTracker::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Mark an active BlueZ link as locally disconnected so its eventual RFCOMM
/// teardown is not counted as an unexpected drop.
pub(crate) fn mark_local_disconnect(peer: MacAddr6) -> Option<u64> {
    tracker_lock().mark_local(peer)
}

pub(crate) fn clear_local_disconnect(peer: MacAddr6, id: u64) {
    tracker_lock().clear_local(peer, id);
}

static OUTBOUND_REFUSALS: OnceLock<Mutex<HashMap<MacAddr6, Instant>>> = OnceLock::new();

fn outbound_refusals() -> &'static Mutex<HashMap<MacAddr6, Instant>> {
    OUTBOUND_REFUSALS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Mark an outbound BlueZ link attempt whose connection was refused by local
/// admission. ConnectProfile then reports an error, but the RFCOMM link itself
/// did connect; the outbound guard records the attempt as a success.
pub(crate) fn mark_outbound_admission_refused(peer: MacAddr6) {
    let now = Instant::now();
    let mut refusals = outbound_refusals().lock().unwrap_or_else(PoisonError::into_inner);
    refusals.retain(|_, deadline| *deadline > now);
    refusals.insert(peer, now + LOCAL_DISCONNECT_GRACE);
}

pub(crate) fn take_outbound_admission_refused(peer: MacAddr6) -> bool {
    let now = Instant::now();
    let mut refusals = outbound_refusals().lock().unwrap_or_else(PoisonError::into_inner);
    refusals.remove(&peer).is_some_and(|deadline| now <= deadline)
}

pub(crate) fn clear_outbound_admission_refused(addr: &str) {
    if let Ok(peer) = addr.parse::<MacAddr6>() {
        let _ = take_outbound_admission_refused(peer);
    }
}

fn duplicate_fd(fd: RawFd) -> Option<OwnedFd> {
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    (dup >= 0).then(|| unsafe { OwnedFd::from_raw_fd(dup) })
}

fn same_open_file(original: RawFd, duplicate: RawFd) -> bool {
    let mut original_stat: libc::stat = unsafe { std::mem::zeroed() };
    let mut duplicate_stat: libc::stat = unsafe { std::mem::zeroed() };
    let original_ok = unsafe { libc::fstat(original, &mut original_stat) } == 0;
    let duplicate_ok = unsafe { libc::fstat(duplicate, &mut duplicate_stat) } == 0;
    original_ok && duplicate_ok && original_stat.st_dev == duplicate_stat.st_dev && original_stat.st_ino == duplicate_stat.st_ino
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkProbe {
    Open,
    Closed,
}

fn probe_link(fd: RawFd) -> LinkProbe {
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
    if ready > 0 && pollfd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return LinkProbe::Closed;
    }
    let mut byte = 0u8;
    let count = unsafe { libc::recv(fd, (&mut byte as *mut u8).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    if count == 0 {
        return LinkProbe::Closed;
    }
    if count < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if matches!(errno, libc::EAGAIN | libc::EWOULDBLOCK | libc::EINTR | libc::EOPNOTSUPP | libc::ENOTSUP | libc::EINVAL) {
            return LinkProbe::Open;
        }
        return LinkProbe::Closed;
    }
    LinkProbe::Open
}

fn monitor_link(id: u64, original: RawFd, duplicate: OwnedFd) {
    let duplicate_fd = duplicate.as_raw_fd();
    let mut observed_closed = false;
    loop {
        let mut pollfd = libc::pollfd {
            fd: duplicate_fd,
            events: libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, 50) };
        if ready > 0 && pollfd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            observed_closed = true;
            break;
        }
        if !same_open_file(original, duplicate_fd) {
            observed_closed = probe_link(duplicate_fd) == LinkProbe::Closed;
            break;
        }
        if probe_link(duplicate_fd) == LinkProbe::Closed {
            observed_closed = true;
            break;
        }
    }
    let should_drop = tracker_lock().finish(id, observed_closed);
    if should_drop {
        backend_metrics(BluetoothBackend::Bluez).record_drop();
    }
    drop(duplicate);
}

fn start_link_monitor(peer: MacAddr6, original: RawFd, duplicate: OwnedFd) -> Option<JoinHandle<()>> {
    let id = tracker_lock().register(peer);
    match std::thread::Builder::new()
        .name("catplay-bt-link".into())
        .spawn(move || monitor_link(id, original, duplicate))
    {
        Ok(handle) => Some(handle),
        Err(_) => {
            tracker_lock().finish(id, false);
            None
        }
    }
}

fn parse_device_peer(device: &str) -> Option<MacAddr6> {
    let (_, remote_mac) = bluez_parse_path(device)?;
    remote_mac.parse().ok()
}

// pub const IAP_UUID: &str = "02030302-1d19-415f-86f2-22a2106a0a77"; // 0000fef0-0000-1000-8000-00805f9b34fb";
// iPhone exposes this UUID as "Wireless iAP v2". Doesn't seem to be used for anything.
pub const IAP_V2_UUID: &str = "02030302-1d19-415f-86f2-22a2106a0a77";
pub const IAP_CHANNEL: u16 = 19;

pub const CARPLAY_EIR_ACCESSORY: &str = "ec884348-cd41-40a2-9727-575d50bf1fd3";
pub const CARPLAY_EIR_PHONE: &str = "2d8d2466-e14d-451c-88bc-7301abea291a";

pub const CARPLAY_HCI_CLASS_ACCESSORY: &str = "0x020040";
pub const CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES: [u8; 2] = [0x20, 0x04];

pub fn generate_iap2_sdp(server_uuid: String, channel: u16) -> String {
    format!(
        r#"
        <?xml version="1.0" encoding="UTF-8" ?>
        <record>
        <!-- Service Class ID List: iAP2 + SPP -->
        <attribute id="0x0001">
            <sequence>
            <uuid value="{server_uuid}"/>
            </sequence>
        </attribute>

        <attribute id="0x0004">
            <sequence>
                <sequence>
                    <uuid value="0x0100"/> <!-- L2CAP -->
                </sequence>
                <sequence>
                    <uuid value="0x0003"/> <!-- RFCOMM -->
                    <uint8 value="{channel}"/> <!-- channel -->
                </sequence>
            </sequence>
        </attribute>

        <!-- Bluetooth Profile Descriptor List: Serial Port -->
        <attribute id="0x0009">
            <sequence>
            <sequence>
                <uuid value="0x1101"/>
                <uint16 value="0x0102"/>
            </sequence>
            </sequence>
        </attribute>

        <attribute id="0x0005">
            <sequence>
                <uuid value="0x1002"/>
            </sequence>
        </attribute>

        <attribute id="0x0008">
            <uint8 value="0xFF"/>
        </attribute>

        <!-- Service Name -->
        <attribute id="0x0100">
            <text value="Wireless iAP"/>
        </attribute>
        </record>
    "#
    )
}

pub(crate) type BluezIapConnectionHandler = Arc<dyn Fn(IapConnection) -> bool + Send + Sync>;
pub(crate) type DbusVariant = dbus::arg::Variant<Box<dyn RefArg + 'static>>;

pub struct IapProfile {
    is_client_profile: bool,

    path: &'static str,
    on_connection: BluezIapConnectionHandler,
    release_callback: Arc<Mutex<dyn FnMut() + Send + 'static>>,
}

impl IapProfile {
    pub fn new(
        is_client_profile: bool,
        path: &'static str,
        on_connection: BluezIapConnectionHandler,
        release_callback: impl FnMut() + Send + 'static,
    ) -> Self {
        Self {
            is_client_profile,
            path,
            on_connection,
            release_callback: Arc::new(Mutex::new(release_callback)),
        }
    }

    fn release(&self) {
        debug!("Release called on profile {}", self.path);
        (self.release_callback.lock().unwrap())();
    }

    pub(crate) fn record_connection_outcome(&self, peer: MacAddr6, accepted: bool) {
        if self.is_client_profile {
            if accepted {
                let _ = take_outbound_admission_refused(peer);
            } else {
                mark_outbound_admission_refused(peer);
            }
        } else if accepted {
            backend_metrics(BluetoothBackend::Bluez).record_connect_without_latency(true);
        }
    }

    fn new_connection(&self, device: &str, fd: DbusOwnedFd, _opts: HashMap<String, DbusVariant>) -> bool {
        let raw_fd = fd.as_fd().as_raw_fd();
        let peer = get_rfcomm_peer_mac(raw_fd).ok();
        let local = get_rfcomm_local_mac(raw_fd).ok();
        let (Some(peer), Some(local)) = (peer, local) else {
            debug!("invalid peer/local addresses, dropping connection");
            if !self.is_client_profile {
                backend_metrics(BluetoothBackend::Bluez).record_connect_without_latency(false);
            }
            return false;
        };

        debug!(
            "New connection from device {} mac {:?} for local {:?} at path {}",
            device, peer, local, self.path
        );
        let duplicate = duplicate_fd(raw_fd);
        let conn = IapConnection::new(self.is_client_profile, fd, peer, local);
        let accepted = (self.on_connection)(conn);
        self.record_connection_outcome(peer, accepted);
        if accepted {
            if let Some(duplicate) = duplicate {
                let _ = start_link_monitor(peer, raw_fd, duplicate);
            }
        }
        accepted
    }

    fn request_disconnection(&self, device: &str) {
        debug!("Request disconnection from {}", device);
        if let Some(peer) = parse_device_peer(device) {
            let _ = mark_local_disconnect(peer);
        }
        // BlueZ sends RequestDisconnection for local/profile disconnects.
        // Unexpected link loss is detected by the RFCOMM close monitor.
    }
}

/// Represents accepted iAP Bluetooth connection.
pub struct IapConnection {
    /// If true this was an outgoing connection, else it was an incoming one.
    ///
    /// This by itself does not imply which side should handshake as an iAP2 client and which as an iAP2 server.
    pub is_client: bool,
    /// The pseudo-TCP file descriptor that can be used for duplex communication.
    pub socket: OwnedFd,
    /// The peer MAC address in form of AA:BB:CC:DD:EE:FF.
    ///
    /// Should always be available if system provides it.
    pub peer: MacAddr6,
    /// The local MAC address in form of AA:BB:CC:DD:EE:FF.
    ///
    /// Should always be available if system provides it.
    pub local: MacAddr6,
    link_guard: Option<Box<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for IapConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IapConnection")
            .field("is_client", &self.is_client)
            .field("socket", &self.socket)
            .field("peer", &self.peer)
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

impl IapConnection {
    pub fn new(is_client: bool, socket: OwnedFd, peer: MacAddr6, local: MacAddr6) -> Self {
        Self {
            is_client,
            socket,
            peer,
            local,
            link_guard: None,
        }
    }

    pub fn set_link_guard(&mut self, guard: Box<dyn Any + Send + Sync>) {
        self.link_guard = Some(guard);
    }

    pub fn take_link_guard(&mut self) -> Option<Box<dyn Any + Send + Sync>> {
        self.link_guard.take()
    }
}

pub(crate) fn register_iap_profile_interface(cr: &mut Crossroads, path: &'static str, profile: IapProfile) {
    let iface = cr.register("org.bluez.Profile1", |b| {
        b.method("Release", (), (), |_, profile: &mut IapProfile, _: ()| {
            profile.release();
            Ok(())
        });

        b.method(
            "NewConnection",
            ("device", "fd", "fd_properties"),
            (),
            |_, profile: &mut IapProfile, (device, fd, opts): (dbus::Path<'static>, DbusOwnedFd, HashMap<String, DbusVariant>)| {
                if profile.new_connection(&device.to_string(), fd, opts) {
                    Ok(())
                } else {
                    Err(dbus_crossroads::MethodErr::failed("iAP2 connection admission revoked"))
                }
            },
        );

        b.method(
            "RequestDisconnection",
            ("device",),
            (),
            |_, profile: &mut IapProfile, (device,): (dbus::Path<'static>,)| {
                profile.request_disconnection(&device.to_string());
                Ok(())
            },
        );
    });

    cr.insert(path, &[iface], profile);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn profile_disconnection_does_not_count_unexpected_drop() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let profile = IapProfile::new(false, "/org/bluez/iap_server", Arc::new(|_| true), || {});
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();

        profile.request_disconnection("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");

        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel = backend_metrics(BluetoothBackend::Kernel).snapshot();
        assert_eq!(bluez, bluez_before);
        assert_eq!(kernel, kernel_before);
    }

    #[test]
    fn unexpected_link_close_counts_once_but_local_disconnect_is_excluded() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();

        // Unexpected peer close: monitor observes closure without local intent.
        let (left, right) = UnixStream::pair().unwrap();
        let peer = MacAddr6::new(2, 0, 0, 0, 1, 1);
        let duplicate = duplicate_fd(left.as_raw_fd()).unwrap();
        let monitor = start_link_monitor(peer, left.as_raw_fd(), duplicate).unwrap();
        drop(right);
        monitor.join().unwrap();
        let after_unexpected = backend_metrics(BluetoothBackend::Bluez).snapshot();
        assert_eq!(after_unexpected.unexpected_drops, bluez_before.unexpected_drops + 1);

        // Local intent suppresses the same closure.
        let (left, right) = UnixStream::pair().unwrap();
        let peer = MacAddr6::new(2, 0, 0, 0, 1, 2);
        let duplicate = duplicate_fd(left.as_raw_fd()).unwrap();
        let monitor = start_link_monitor(peer, left.as_raw_fd(), duplicate).unwrap();
        assert!(mark_local_disconnect(peer).is_some());
        drop(right);
        monitor.join().unwrap();
        let after_local = backend_metrics(BluetoothBackend::Bluez).snapshot();
        assert_eq!(after_local.unexpected_drops, after_unexpected.unexpected_drops);
        assert_eq!(backend_metrics(BluetoothBackend::Kernel).snapshot(), kernel_before);
    }

    #[test]
    fn outbound_profile_new_connection_does_not_double_count_manager_connect() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let profile = IapProfile::new(true, "/org/bluez/iap_client", Arc::new(|_| true), || {});
        let peer = MacAddr6::new(2, 0, 0, 0, 1, 9);

        let attempt = crate::metrics::ConnectAttemptGuard::new(BluetoothBackend::Bluez, Instant::now(), true);
        profile.record_connection_outcome(peer, true);
        attempt.finish(true);

        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        assert_eq!(bluez.connect_attempts, bluez_before.connect_attempts + 1);
        assert_eq!(bluez.connect_successes, bluez_before.connect_successes + 1);
        assert_eq!(bluez.connect_latency_ms.count, bluez_before.connect_latency_ms.count + 1);
        assert_eq!(bluez.reconnect_attempts, bluez_before.reconnect_attempts + 1);
        assert_eq!(bluez.reconnect_successes, bluez_before.reconnect_successes + 1);
        assert_eq!(backend_metrics(BluetoothBackend::Kernel).snapshot(), kernel_before);
    }

    #[test]
    fn inbound_profile_connect_records_attempt_without_latency() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let profile = IapProfile::new(false, "/org/bluez/iap_server", Arc::new(|_| true), || {});
        let peer = MacAddr6::new(2, 0, 0, 0, 1, 10);

        profile.record_connection_outcome(peer, true);

        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        assert_eq!(bluez.connect_attempts, bluez_before.connect_attempts + 1);
        assert_eq!(bluez.connect_successes, bluez_before.connect_successes + 1);
        assert_eq!(bluez.connect_latency_ms.count, bluez_before.connect_latency_ms.count);
    }
}
