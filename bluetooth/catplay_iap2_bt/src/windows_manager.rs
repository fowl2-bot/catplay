//! Windows Bluetooth manager. WinRT owns radio/pairing policy; this layer owns
//! RFCOMM registration, admission, and iAP2 session bridging.
use std::{
    io,
    str::FromStr,
    sync::{Arc, Mutex},
};

use catplay_bt::{
    windows_bluetooth_address, IAP_CLIENT_UUID, IAP_SERVER_UUID, WindowsBluetoothError, WindowsRfcommService, WindowsRfcommStream,
};
use catplay_iap2_client::{
    tokio::{AsyncClient, AsyncClientStream},
    CsmRemote, CsmSession, CsmSessionCallback,
};
use catplay_util::{event_select, EventReconciler};
use log::{info, warn};
use macaddr::MacAddr6;
use tokio::io::duplex;
use windows::core::GUID;

use super::{registration_admitted, while_registration_live};

#[derive(thiserror::Error, Debug)]
pub enum BluetoothError {
    #[error("Invalid adapter name: {0}")]
    InvalidAdapter(String),
    #[error("BlueZ iAP2 profile registration lost")]
    ProfileLost,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("Windows Bluetooth error: {0}")]
    Windows(#[from] WindowsBluetoothError),
}

pub type BluetoothResult<T> = Result<T, BluetoothError>;

type ConnectionHandler = Arc<dyn Fn(WindowsRfcommStream) -> bool + Send + Sync>;

// Opt-in, fixed stage labels only. Never emit addresses or packet contents.
fn bt_trace(stage: &str) {
    if std::env::var_os("CATPLAY_BT_DIAGNOSTICS").is_some_and(|v| v == "1") {
        eprintln!("BT_PHASE={stage}");
    }
}

fn uuid(value: &str) -> BluetoothResult<GUID> {
    GUID::try_from(value).map_err(|err| {
        BluetoothError::Windows(WindowsBluetoothError::WinRt {
            stage: "parse Bluetooth UUID",
            source: err,
        })
    })
}

pub struct BluetoothManager {
    server: bool,
    enabled: bool,
    mac_addr: Option<String>,
    adapter: String,
    csm: CsmSessionCallback,
    last_connect: Arc<Mutex<Option<MacAddr6>>>,
    registration_live: tokio::sync::watch::Sender<bool>,
    admission: Arc<dyn Fn() -> bool + Send + Sync>,
    allowed_peer: Option<MacAddr6>,
    service: Option<WindowsRfcommService>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
    handler: Option<ConnectionHandler>,
}

impl BluetoothManager {
    pub fn new<T: CsmSession, F: Fn() -> T + Send + Sync + 'static>(
        server: bool,
        _hcihacks: bool,
        _carplay: bool,
        adapter: &str,
        csm: F,
    ) -> Self {
        let csm: CsmSessionCallback = Arc::new(move || Box::new(csm()));
        Self {
            server,
            enabled: false,
            mac_addr: None,
            adapter: adapter.into(),
            csm,
            last_connect: Default::default(),
            registration_live: tokio::sync::watch::channel(false).0,
            admission: Arc::new(|| true),
            allowed_peer: None,
            service: None,
            accept_task: None,
            handler: None,
        }
    }

    pub fn is_iap2_registered(&self) -> bool {
        self.service
            .as_ref()
            .is_some_and(|service| *service.registration().borrow())
    }

    pub async fn start_power(adapter: &str, _alias: &str) -> BluetoothResult<()> {
        // Windows radio power/discoverability is OS-owned. Validate the adapter
        // is present and on so callers get an explicit failure state.
        windows_bluetooth_address(adapter).await?;
        Ok(())
    }

    pub async fn invite_iphone(adapter: &str, iphone_bt_mac: &MacAddr6) -> BluetoothResult<()> {
        let stream = WindowsRfcommStream::connect(*iphone_bt_mac, uuid(IAP_CLIENT_UUID)?).await?;
        // A static invitation has no active iAP2 session owner. Closing the
        // socket is safer than silently dropping an unauthenticated session.
        drop(stream);
        Err(BluetoothError::Windows(WindowsBluetoothError::WinRt {
            stage: "invite iPhone without active Windows BluetoothManager session handler",
            source: windows::core::Error::new(
                windows::core::HRESULT(0x80004005u32 as i32),
                "active BluetoothManager required to own invited iAP2 session",
            ),
        }))
    }

    /// Explicit outbound SSP Just Works / ConfirmOnly pairing. Windows owns the
    /// association UI and may show desktop consent; this never silently accepts
    /// numeric comparison, PIN, or unexpected ceremonies. Incoming phone-initiated
    /// pairing remains a separate OS/app validation gate.
    pub async fn pair_confirm_only(_adapter: &str, peer: &MacAddr6) -> BluetoothResult<()> {
        Ok(catplay_bt::pair_device_confirm_only(
            *peer,
            catplay_bt::windows_pairing::PairingPolicy::just_works(),
        )
        .await?)
    }

    pub async fn query_mac(adapter: &str) -> BluetoothResult<MacAddr6> {
        Ok(windows_bluetooth_address(adapter).await?)
    }

    pub async fn start(&mut self) -> BluetoothResult<()> {
        self.start_with_alias("CatPlay").await
    }

    pub async fn start_with_alias(&mut self, _alias: &str) -> BluetoothResult<()> {
        self.shutdown().await;
        self.registration_live.send_replace(false);
        self.registration_live = tokio::sync::watch::channel(true).0;
        let registration = self.registration_live.subscribe();

        bt_trace("checking_adapter_and_radio");
        let mac = windows_bluetooth_address(&self.adapter).await?;
        bt_trace("adapter_radio_ready");
        self.mac_addr = Some(mac.to_string());

        let service_uuid = if self.server { IAP_CLIENT_UUID } else { IAP_SERVER_UUID };
        bt_trace("registering_rfcomm");
        let (service, mut incoming) = WindowsRfcommService::start(&self.adapter, uuid(service_uuid)?).await?;
        let service_registration = service.registration();
        self.service = Some(service);
        self.enabled = true;
        bt_trace("rfcomm_registered");

        let handler = self.make_handler();
        self.handler = Some(handler.clone());
        let admission = self.admission.clone();
        let accept_registration = registration.clone();
        let accept_task = tokio::spawn(async move {
            while_registration_live(accept_registration.clone(), async move {
                loop {
                    tokio::select! {
                        biased;
                        changed = async {
                            let mut reg = service_registration.clone();
                            reg.changed().await
                        } => {
                            if changed.is_err() || !*service_registration.borrow() {
                                return;
                            }
                        }
                        stream = incoming.recv() => {
                            let Some(stream) = stream else { return; };
                            bt_trace("incoming_rfcomm");
                            if !registration_admitted(&accept_registration, admission.as_ref()) {
                                drop(stream);
                                continue;
                            }
                            let _ = handler(stream);
                        }
                    }
                }
            })
            .await;
        });
        self.accept_task = Some(accept_task);
        info!("Started Windows iAP2 Bluetooth server");
        Ok(())
    }

    fn make_handler(&self) -> ConnectionHandler {
        let registration = self.registration_live.subscribe();
        let admission = self.admission.clone();
        let csm = self.csm.clone();
        let allowed_peer = self.allowed_peer;
        let server = self.server;
        let handle = tokio::runtime::Handle::current();
        let last_connect = self.last_connect.clone();
        let permits = Arc::new(tokio::sync::Semaphore::new(8));
        Arc::new(move |stream| {
            if !registration_admitted(&registration, admission.as_ref()) {
                return false;
            }
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                warn!("Windows Bluetooth session limit reached");
                return false;
            };
            let (peer, local) = match stream.addresses() {
                Ok(addresses) => addresses,
                Err(err) => {
                    warn!("Failed to read Windows RFCOMM peer/local addresses: {err}");
                    return false;
                }
            };
            if !registration_admitted(&registration, admission.as_ref()) {
                return false;
            }
            if allowed_peer.is_some_and(|allowed| allowed != peer) {
                bt_trace("peer_rejected");
                warn!("Rejected RFCOMM peer outside explicit LAN peer allowlist");
                return false;
            }
            bt_trace("peer_admitted");
            info!("New Bluetooth iAP2 conn from peer: {}", peer);
            last_connect.lock().unwrap().replace(peer);

            let registration = registration.clone();
            let admission = admission.clone();
            let csm = csm.clone();
            handle.spawn(async move {
                let _permit = permit;
                if !registration_admitted(&registration, admission.as_ref()) {
                    return;
                }
                let (app, rfcomm) = duplex(64 * 1024);
                let bridge = tokio::spawn(async move { stream.bridge(rfcomm).await });
                let session = (csm)();
                let task = AsyncClient::new(server, CsmRemote::bluetooth(peer, local), session);
                let mut t = AsyncClientStream::new(task.0, task.1, app);
                bt_trace("iap2_session_started");
                while_registration_live(registration, async {
                    loop {
                        if !admission() {
                            return;
                        }
                        if let Err(err) = t.reconcile().await {
                            bt_trace("iap2_session_ended_or_error");
                            warn!("Reached final/error state for Bluetooth iAP2 session with {}: {}", peer, err);
                            return;
                        }
                        event_select!(t);
                    }
                })
                .await;
                bt_trace("rfcomm_session_closing");
                bridge.abort();
                match bridge.await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => warn!("Windows RFCOMM bridge ended for {peer}: {err}"),
                    Err(err) if err.is_cancelled() => {}
                    Err(err) => warn!("Windows RFCOMM bridge task failed for {peer}: {err}"),
                }
            });
            true
        })
    }

    pub fn get_last_connected(&mut self) -> Option<MacAddr6> {
        *self.last_connect.lock().unwrap()
    }

    pub fn iap2_pager(&self) -> Option<BluetoothPager> {
        let handler = self.handler.as_ref()?.clone();
        if !self.is_iap2_registered() {
            return None;
        }
        Some(BluetoothPager {
            adapter: self.adapter.clone(),
            allowed_peer: self.allowed_peer,
            registration: self.registration_live.subscribe(),
            admission: self.admission.clone(),
            handler: Some(handler),
        })
    }

    pub async fn shutdown(&mut self) {
        self.registration_live.send_replace(false);
        self.handler = None;
        if let Some(task) = self.accept_task.take() {
            task.abort();
            let _ = task.await;
        }
        self.service.take();
        self.enabled = false;
    }

    /// Must be set before starting registration; handlers snapshot the pin.
    pub fn set_allowed_peer(&mut self, peer: MacAddr6) {
        self.allowed_peer = Some(peer);
    }

    pub fn set_connection_admission(&mut self, admission: impl Fn() -> bool + Send + Sync + 'static) {
        self.admission = Arc::new(admission);
    }
}

impl Drop for BluetoothManager {
    fn drop(&mut self) {
        self.registration_live.send_replace(false);
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        self.service.take();
    }
}

#[derive(Clone)]
pub struct BluetoothPager {
    adapter: String,
    allowed_peer: Option<MacAddr6>,
    registration: tokio::sync::watch::Receiver<bool>,
    admission: Arc<dyn Fn() -> bool + Send + Sync>,
    handler: Option<ConnectionHandler>,
}

impl BluetoothPager {
    pub async fn connect(&self, adapter: &str, addr: &str, admit: impl Fn() -> bool + Send + Sync + 'static) -> BluetoothResult<()> {
        if self.adapter != adapter {
            return Err(BluetoothError::InvalidAdapter(adapter.to_owned()));
        }
        let peer = MacAddr6::from_str(addr)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth peer address"))?;
        if self.allowed_peer.is_some_and(|allowed| allowed != peer) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Bluetooth peer is outside explicit LAN peer allowlist").into());
        }
        if !registration_admitted(&self.registration, self.admission.as_ref()) || !admit() {
            return Err(BluetoothError::ProfileLost);
        }
        let handler = self.handler.clone().ok_or(BluetoothError::ProfileLost)?;
        bt_trace("outbound_rfcomm_connecting");
        let stream = WindowsRfcommStream::connect(peer, uuid(IAP_CLIENT_UUID)?).await?;
        bt_trace("outbound_rfcomm_connected");
        if !registration_admitted(&self.registration, self.admission.as_ref()) || !admit() {
            return Err(BluetoothError::ProfileLost);
        }
        if !handler(stream) {
            return Err(BluetoothError::ProfileLost);
        }
        Ok(())
    }
}
