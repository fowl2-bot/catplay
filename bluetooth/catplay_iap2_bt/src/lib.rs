use std::{io, str::FromStr};
use std::{net::TcpStream, os::fd::OwnedFd, sync::Mutex};
use std::{sync::Arc, time::Duration};

use catplay_bt::{BluezError, BluezManager, CARPLAY_EIR_ACCESSORY, CARPLAY_EIR_PHONE, CARPLAY_HCI_CLASS_ACCESSORY_MGMT_BYTES, HciSocket};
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

// A late remote completion carries its original registration receiver.
// It is never rebound to a new car/registration.
fn registration_admitted(registration: &tokio::sync::watch::Receiver<bool>, admission: &dyn Fn() -> bool) -> bool {
    *registration.borrow() && admission()
}

async fn while_registration_live(mut registration: tokio::sync::watch::Receiver<bool>, task: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        _ = registration.wait_for(|live| !*live) => {},
        _ = task => {},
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
    csm: CsmSessionCallback,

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

        Self {
            server,
            hcihacks,
            carplay,

            enabled: false,
            mac_addr: None,
            adapter: adapter.into(),
            bluez: None,
            csm,
            last_connect: Default::default(),
            registration_live: tokio::sync::watch::channel(false).0,
            admission: Arc::new(|| true),
        }
    }

    /// Registration validity includes D-Bus connection loss, even if BlueZ
    /// never had a chance to send Profile1.Release.
    pub fn is_iap2_registered(&self) -> bool {
        self.bluez
            .as_ref()
            .is_some_and(BluezManager::is_iap2_active)
    }

    /// Sets Powered = true on Bluetooth adapter.
    pub async fn start_power(adapter: &str, alias: &str) -> BluetoothResult<()> {
        let bluez = BluezManager::new();
        bluez.set_alias(adapter, alias).await?;
        bluez.set_powered(adapter, true).await?;
        Ok(())
    }

    /// Invites trusted iPhone to connect to iAP2 profile.
    pub async fn invite_iphone(adapter: &str, iphone_bt_mac: &MacAddr6) -> BluetoothResult<()> {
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
        let bluez = BluezManager::new();
        let addr = bluez.get_address(adapter).await?;
        let mac = MacAddr6::from_str(&addr).map_err(|_| io::Error::other("invalid MAC address"))?;
        Ok(mac)
    }

    /// Starts Bluetooth iAP2 server - requires BlueZ to be running and given HCI device to be active.
    ///
    /// Early in the boot process this function may fail, and can be externally retried again in intervals.
    pub async fn start(&mut self) -> BluetoothResult<()> {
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

    pub fn iap2_pager(&self) -> Option<catplay_bt::Iap2Pager> {
        self.bluez.as_ref()?.iap2_pager()
    }

    pub async fn shutdown(&mut self) {
        self.registration_live.send_replace(false);
        if let Some(bluez) = self.bluez.as_mut() {
            bluez.unregister_iap2_and_wait().await;
        }
    }

    pub fn set_connection_admission(&mut self, admission: impl Fn() -> bool + Send + Sync + 'static) {
        self.admission = Arc::new(admission);
    }

    async fn start_iap2(&mut self) -> BluetoothResult<()> {
        // Each registration has an immutable lifetime. Revocation never
        // re-enables old Profile1 callbacks, even after the next registration.
        self.registration_live.send_replace(false);
        self.registration_live = tokio::sync::watch::channel(true).0;
        let registration = self.registration_live.subscribe();
        let admission = self.admission.clone();
        let handle = tokio::runtime::Handle::current();
        let csm = self.csm.clone();
        let server = self.server;

        let last_connect = self.last_connect.clone();
        self.bluez
            .as_mut()
            .unwrap()
            .register_iap2(server, move |conn| {
                if !registration_admitted(&registration, admission.as_ref()) {
                    return false;
                }
                info!("New Bluetooth iAP2 conn from peer: {}", conn.peer);

                let socket = prepare_rfcomm_socket(conn.socket);

                match socket {
                    Err(err) => {
                        error!("Failed to wrap Bluetooth socket: {}", err);
                        false
                    }
                    Ok(socket) => {
                        // Do not persist a failed NewConnection as the last
                        // successful peer, or reconnect will page a broken fd.
                        last_connect.lock().unwrap().replace(conn.peer);
                        let registration = registration.clone();
                        let admission = admission.clone();
                        let csm = csm.clone();
                        handle.spawn(async move {
                            if !registration_admitted(&registration, admission.as_ref()) {
                                return;
                            }
                            let session = (csm)();
                            let task = AsyncClient::new(server, CsmRemote::bluetooth(conn.peer, conn.local), session);
                            let mut t = AsyncClientStream::new(task.0, task.1, socket);

                            // Drop the stream on revocation even when idle or
                            // waiting on an asynchronous protocol operation.
                            while_registration_live(registration, async {
                                loop {
                                    if !admission() {
                                        return;
                                    }
                                    if let Err(err) = t.reconcile().await {
                                        warn!("Reached final/error state for Bluetooth iAP2 session with {}: {}", conn.peer, err);
                                        return;
                                    }
                                    event_select!(t);
                                }
                            })
                            .await;
                        });
                        true
                    }
                }
            })
            .await?;

        info!("Started iAP2 Bluetooth server");
        Ok(())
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
mod registration_epoch_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::{oneshot, watch};

    #[tokio::test]
    async fn delayed_remote_completion_cannot_join_next_registration() {
        let (old_owner, old_callback) = watch::channel(true);
        let (dispatched, dispatched_rx) = oneshot::channel();
        let (complete, complete_rx) = oneshot::channel();
        let remote = tokio::spawn(async move {
            dispatched.send(()).unwrap();
            complete_rx.await.unwrap();
            registration_admitted(&old_callback, &|| true)
        });
        dispatched_rx.await.unwrap();
        old_owner.send_replace(false);
        let (_new_owner, new_callback) = watch::channel(true);
        assert!(registration_admitted(&new_callback, &|| true));
        complete.send(()).unwrap();
        assert!(!remote.await.unwrap());
    }

    #[tokio::test]
    async fn revocation_cancels_an_idle_admitted_stream() {
        let (owner, callback) = watch::channel(true);
        let (started, started_rx) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let signal = finished.clone();
        let task = tokio::spawn(async move {
            while_registration_live(callback, async move {
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            })
            .await;
            signal.store(true, Ordering::Release);
        });
        started_rx.await.unwrap();
        owner.send_replace(false);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(finished.load(Ordering::Acquire));
    }

    #[test]
    fn current_car_admission_is_required_even_with_live_registration() {
        let (_owner, callback) = watch::channel(true);
        assert!(!registration_admitted(&callback, &|| false));
        assert!(registration_admitted(&callback, &|| true));
    }
}
