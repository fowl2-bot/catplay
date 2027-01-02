use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use catplay_carplay::{
    carplay_rx::sink::AirPlayServerShared,
    carplay_tx::{AirPlayTransmitterImpl, AirPlayTransmitterSessionError, TeardownGuard},
};
use catplay_carplay_rx_gadget::{CarPlayWirelessGadget, CarPlayWirelessGadgetError, CarPlayWirelessGadgetState};
use catplay_carplay_tx_gadget::client::{CarPlayUsbClientGadget, CarPlayUsbClientGadgetError, CarPlayUsbClientGadgetStatus};
use catplay_hap::HomekitStorageRef;
use catplay_iap2_usb::GadgetError;
use catplay_mfi::MfiDeficeRef;
use catplay_util::{
    AbortOnDropHandle, AsyncShutdown, EventReconciler, EventSleeper, EventToken, Reconcilable, Reconciler, deadline_after, event_select,
    mpsc, spawn,
};
use log::{debug, error, info, warn};
use tokio::sync::Mutex as TokioMutex;

use crate::now_playing_source::{NowPlayingHub, NowPlayingSource};
use crate::phone_control::PhoneControlRunner;
use crate::proxy_rpc::{CarManager, CarPlayRxSession, TxAdapter, TxAdapterOp, WeakPhoneSession};

pub struct ProdGadgetConfig {
    pub homekit_rx: HomekitStorageRef,
    pub homekit_tx: HomekitStorageRef,
    pub mfi: Option<MfiDeficeRef>,

    // Car side UDC. None = autodiscover only UDC, Some = UDC name
    pub udc_tx: Option<String>,
    // Extra UDC for optional USB receive. None = disabled, Some = UDC name
    pub udc_rx: Option<String>,

    pub bt_name: String,
    pub hci: String,
    pub iface: String,
    pub wpa: bool,
    pub ssid: String,
    pub channel: Option<u8>,
    pub passphrase: String,

    pub bt_cache_file: String,
    pub persist_dir: Option<PathBuf>,
    pub headunit_video_profiles: crate::headunit_video_profile::HeadUnitVideoProfiles,
}

pub struct ProdGadget {
    cfg: ProdGadgetConfig,
    status: Option<crate::status::StatusPublisher>,

    rx: Option<Reconciler<CarPlayWirelessGadget<CarPlayRxSession>>>,
    // rx_usb: Option<Reconciler<CarPlayUsbGadget<CarPlayRxSession>>>,
    tx: Option<Reconciler<CarPlayUsbClientGadget>>,
    pending_transmitter: Arc<TokioMutex<Option<TeardownGuard<AirPlayTransmitterImpl>>>>,

    last_tx: Arc<Mutex<Option<ProdGadgetSession>>>,
    manager_task: Option<AbortOnDropHandle<()>>,
    burst_wakeups: bool,
    phone_control: Option<PhoneControlRunner>,
}

#[derive(Clone, PartialEq, Debug, thiserror::Error)]
pub enum ProdGadgetError {
    #[error("Rx error: {0}")]
    Rx(#[from] CarPlayWirelessGadgetError),
    #[error("Tx error: {0}")]
    Tx(#[from] CarPlayUsbClientGadgetError),

    #[error("Failed to setup usb client, missing udc? {0}")]
    FailedToSetupUsbClient(GadgetError),

    #[error("Transmitter reached eof before pickup: {0}")]
    UnpickedTransmitterEof(#[from] AirPlayTransmitterSessionError),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ProdGadgetState {
    Initial,
    WaitingForUdc,
    WaitingForUsbTransmitterGadget,
    WaitingForWirelessCarPlayGadget,

    WaitingForCar,
    WaitingForIPhone,

    Running,
}

type LocalResult<T> = Result<T, LocalError>;
type LocalStatus = LocalResult<LocalState>;
type LocalError = ProdGadgetError;
type LocalState = ProdGadgetState;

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

fn stale_car_session(last_tx: Option<&ProdGadgetSession>) -> bool {
    last_tx.is_some_and(|session| !session.is_live())
}

fn car_session_alive(last_tx: Option<&ProdGadgetSession>) -> bool {
    last_tx.is_some_and(|session| session.is_live())
}

fn waiting_for_iphone_next_state(tx_ready: bool, rx_receiving: bool, tx_transmitting: bool) -> LocalState {
    match (tx_ready, rx_receiving, tx_transmitting) {
        (true, true, true) => ProdGadgetState::Running,
        (true, _, _) => ProdGadgetState::WaitingForIPhone,
        (false, _, _) => ProdGadgetState::WaitingForCar,
    }
}

fn running_next_state(still_receiving: bool, still_transmitting: bool) -> LocalState {
    if still_receiving && still_transmitting {
        ProdGadgetState::Running
    } else {
        ProdGadgetState::WaitingForCar
    }
}

impl ProdGadget {
    const RESTART_DELAY: Duration = Duration::from_millis(1000);

    pub fn new(cfg: ProdGadgetConfig) -> Reconciler<Self> {
        Self::new_with_status(cfg, None)
    }

    pub(crate) fn new_with_status(cfg: ProdGadgetConfig, status: Option<crate::status::StatusPublisher>) -> Reconciler<Self> {
        let phone_control = cfg
            .persist_dir
            .as_deref()
            .map(|dir| PhoneControlRunner::new(dir, crate::phone_picker::PhoneBridge::shared(), &cfg.bt_name));
        Reconciler::new(
            Self {
                phone_control,
                cfg,
                status,
                // rx_usb: None,
                rx: None,
                tx: None,
                pending_transmitter: Default::default(),
                last_tx: Default::default(),
                manager_task: None,
                burst_wakeups: false,
            },
            Ok(ProdGadgetState::Initial),
        )
    }

    // Retire the whole receiver registration epoch before admitting another car.
    // A detached BlueZ ConnectProfile can outlive its Rust future; the old
    // callback and RTSP factory must never be reused by a new car.
    async fn revoke_car(&mut self) {
        if let Some(car) = self.last_tx.lock().unwrap().take() {
            car.revoke();
        }
        let manager = self.manager_task.take();
        if let Some(task) = manager.as_ref() {
            task.abort();
        }
        if let Some(mut rx) = self.rx.take() {
            rx.child_mut().set_invites_blocked(true);
            rx.shutdown().await;
        }
        // Wait for the old transmitter guard to drop before picking up a new one.
        if let Some(task) = manager {
            let _ = task.await;
        }
    }
}

impl Drop for ProdGadget {
    fn drop(&mut self) {
        if let Some(car) = self.last_tx.lock().unwrap().as_ref() {
            car.revoke();
        }
    }
}

impl AsyncShutdown for ProdGadget {
    async fn shutdown(&mut self) {
        self.pending_transmitter.lock().await.take();

        self.revoke_car().await;
        // if let Some(mut rx_usb) = self.rx_usb.take() {
        //     rx_usb.shutdown().await;
        // }
        if let Some(mut tx) = self.tx.take() {
            tx.shutdown().await;
        }
    }
}

#[derive(Clone)]
pub struct ProdGadgetSession {
    pub proxy_tx: mpsc::UnboundedSender<TxAdapterOp>,
    ready: Arc<AtomicBool>,
    sources: Arc<Mutex<Vec<WeakPhoneSession>>>,
}

impl ProdGadgetSession {
    fn new(proxy_tx: mpsc::UnboundedSender<TxAdapterOp>) -> Self {
        Self {
            proxy_tx,
            ready: Arc::new(AtomicBool::new(true)),
            sources: Default::default(),
        }
    }

    fn is_live(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.proxy_tx.is_closed()
    }

    fn revoke(&self) {
        let mut sources = self.sources.lock().unwrap();
        self.ready.store(false, Ordering::Release);
        for source in sources.drain(..).filter_map(|s| s.upgrade()) {
            source.retire();
        }
    }

    /// Each invocation gets a fresh phone incarnation on this exact car
    /// epoch. Both legacy and prepared shared receivers use this factory.
    fn receiver_factory(&self) -> impl Fn() -> CarPlayRxSession + Send + Sync + 'static + use<> {
        let car = self.clone();
        move || {
            // Serialize registration with car revocation; a sink that has
            // already queued work must lose its phone token too.
            let mut sources = car.sources.lock().unwrap();
            if !car.is_live() {
                return CarPlayRxSession::reject();
            }
            sources.retain(|s| s.upgrade().is_some());
            let tx = TxAdapter::new(car.proxy_tx.clone());
            sources.push(tx.source().downgrade());
            let epoch = car.clone();
            CarPlayRxSession::new(tx).with_admission(move || epoch.is_live())
        }
    }
}

fn tx_is_ready(state: &Result<CarPlayUsbClientGadgetStatus, CarPlayUsbClientGadgetError>) -> bool {
    matches!(
        state,
        Ok(CarPlayUsbClientGadgetStatus::Transmitting | CarPlayUsbClientGadgetStatus::TransmitterReadyForPickup)
    )
}

impl EventSleeper for ProdGadget {
    async fn sleep(&mut self) -> Option<EventToken> {
        let mut pending_transmitter = self.pending_transmitter.lock().await;
        let fallback = if self.burst_wakeups {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(500)
        };

        event_select!(
            pending_transmitter.as_mut(),
            self.tx,
            // self.rx_usb,
            self.rx,
            deadline_after(fallback)
        )
    }
}

impl Reconcilable for ProdGadget {
    type Output = LocalStatus;

    async fn on_update(&mut self, new: LocalStatus) -> LocalStatus {
        match new {
            Ok(ref ok) => info!("Progressing -> {ok:?}"),
            Err(ref err) => error!("Entered error state: {err:?}"),
        };

        if new.is_err() {
            debug!("Cleaning up due to error state");
            self.pending_transmitter.lock().await.take();
            self.revoke_car().await;
        }

        self.burst_wakeups = new.is_err()
            || matches!(
                new,
                Ok(ProdGadgetState::Initial)
                    | Ok(ProdGadgetState::WaitingForUdc)
                    | Ok(ProdGadgetState::WaitingForUsbTransmitterGadget)
                    | Ok(ProdGadgetState::WaitingForWirelessCarPlayGadget)
            );

        new
    }

    async fn render(&mut self, prev: LocalStatus, update: Instant) -> LocalStatus {
        // Reconcile physical TX health before any wireless work.
        let _ = self.tx.reconcile().await;
        // Phone commands are served in every state, including error backoff.
        if let Some(control) = self.phone_control.as_mut() {
            control.tick(self.rx.as_mut().map(|rx| rx.child_mut())).await;
        }
        let Ok(_status) = prev.as_ref() else {
            let err = prev.err().unwrap();

            if update.elapsed() > Self::RESTART_DELAY {
                return LocalState::Initial.into();
            }

            return err.into();
        };

        if self.tx.is_none() {
            let location_sink = crate::now_playing_source::telemetry_enabled()
                .then(crate::now_playing_source::car_location_sink);
            let gadget = CarPlayUsbClientGadget::new_with_location_sink(
                "default",
                "aa:bb:cc:dd:ee:ff",
                self.cfg.udc_tx.as_deref(),
                self.cfg.homekit_tx.clone(),
                false,
                location_sink,
            )
            .map_err(|err| LocalError::FailedToSetupUsbClient(err))?;
            self.tx.replace(gadget);
        }
        {
            let mut pending_transmitter = self.pending_transmitter.lock().await;
            if let Err(err) = pending_transmitter.reconcile().await {
                return Err(err)?;
            }
        }

        let tx_ready = self.tx.as_ref().is_some_and(|tx| tx_is_ready(tx.state()));
        let replacement = self
            .tx
            .as_ref()
            .is_some_and(|tx| matches!(tx.state(), Ok(CarPlayUsbClientGadgetStatus::TransmitterReadyForPickup)));
        let stale = stale_car_session(self.last_tx.lock().unwrap().as_ref());
        if !tx_ready || replacement || stale {
            self.revoke_car().await;
        }

        // Only a physically ready transmitter can create a receiver epoch.
        if tx_ready
            && self.manager_task.is_none()
            && let Some(transmitter) = self.tx.as_mut().unwrap().child_mut().pop_transmitter()
        {
            let (proxy_tx, proxy_rx) = mpsc::unbounded();
            let car = ProdGadgetSession::new(proxy_tx);
            match CarManager::new_with_status(
                transmitter,
                proxy_rx,
                self.cfg.persist_dir.clone(),
                self.cfg.hci.clone(),
                self.status.clone(),
                self.cfg.headunit_video_profiles.clone(),
            )
            .await
            {
                Ok(manager) => {
                    self.manager_task = Some(spawn(manager.worker()));
                    self.last_tx.lock().unwrap().replace(car);
                    let _ = self.tx.reconcile().await;
                }
                Err(err) => warn!("Failed to construct car transmitter session: {err:?}"),
            }
        }

        // Snapshot once; the callback captures this exact generation, never
        // the mutable next-car slot. Channel closure also revokes admission.
        let car = self
            .last_tx
            .lock()
            .unwrap()
            .clone()
            .filter(ProdGadgetSession::is_live);
        // Once the manager owns the picked-up guard, ReadyForPickup would
        // mean another transmitter is pending, not that this epoch is ready.
        let car_live = self
            .tx
            .as_ref()
            .is_some_and(|tx| matches!(tx.state(), Ok(CarPlayUsbClientGadgetStatus::Transmitting)))
            && car.is_some();
        if car_live {
            if self.rx.is_none() {
                let car = car.unwrap();
                let factory = car.receiver_factory();
                let now_playing = self
                    .cfg
                    .mfi
                    .clone()
                    .filter(|_| {
                        crate::now_playing_source::enabled()
                            || crate::now_playing_source::device_time_enabled()
                            || crate::now_playing_source::telemetry_enabled()
                    })
                    .map(|mfi| {
                        NowPlayingSource::new(mfi, self.cfg.bt_name.clone(), NowPlayingHub::shared())
                            .with_metadata(crate::now_playing_source::enabled())
                            .with_telemetry(crate::now_playing_source::telemetry_enabled())
                    });
                let sink_factory = move || factory().with_now_playing(now_playing.clone());
                let mut rx = CarPlayWirelessGadget::new(
                    self.cfg.homekit_rx.clone(),
                    self.cfg.mfi.clone(),
                    AirPlayServerShared::new(),
                    &self.cfg.bt_name,
                    &self.cfg.hci,
                    &self.cfg.iface,
                    &self.cfg.ssid,
                    Some(&self.cfg.passphrase),
                    self.cfg.wpa,
                    self.cfg.channel,
                    Some(&self.cfg.bt_cache_file),
                    sink_factory,
                );
                rx.child_mut()
                    .set_connection_admission(move || car.is_live());
                self.rx.replace(rx);
            }
            let _ = self.rx.reconcile().await;
        } else {
            self.revoke_car().await;
        }
        // The manager can exit during RX reconcile; close that generation
        // before exposing any ready state.
        let car_live = car_live && car_session_alive(self.last_tx.lock().unwrap().as_ref());
        if !car_live {
            self.revoke_car().await;
        }
        let tx = self.tx.as_ref().unwrap();
        let rx_receiving = self
            .rx
            .as_ref()
            .is_some_and(|rx| matches!(rx.state(), Ok(CarPlayWirelessGadgetState::Receiving)));
        let tx_ready = car_live && tx_is_ready(tx.state());
        let tx_transmitting = car_live && matches!(tx.state(), Ok(CarPlayUsbClientGadgetStatus::Transmitting));
        if let Some(status) = self.status.as_ref() {
            use crate::status::LinkState;
            let (car, failed) = match self.tx.as_ref().map(|tx| tx.state()) {
                Some(Ok(CarPlayUsbClientGadgetStatus::Transmitting | CarPlayUsbClientGadgetStatus::TransmitterReadyForPickup)) => {
                    (LinkState::Connected, false)
                }
                Some(Ok(
                    CarPlayUsbClientGadgetStatus::WaitingForInvite
                    | CarPlayUsbClientGadgetStatus::Invited { .. }
                    | CarPlayUsbClientGadgetStatus::Connecting,
                )) => (LinkState::Connecting, false),
                Some(Ok(_)) => (LinkState::Disconnected, false),
                Some(Err(_)) => (LinkState::Unavailable, true),
                None => (LinkState::Unknown, false),
            };
            let inviting = matches!(
                self.rx.as_ref().map(|rx| rx.state()),
                Some(Ok(CarPlayWirelessGadgetState::Inviting))
            );
            status.transport(car, inviting, failed);
        }

        match _status {
            ProdGadgetState::Initial => ProdGadgetState::WaitingForUdc.into(),
            ProdGadgetState::WaitingForUdc => ProdGadgetState::WaitingForUsbTransmitterGadget.into(),
            ProdGadgetState::WaitingForUsbTransmitterGadget => ProdGadgetState::WaitingForWirelessCarPlayGadget.into(),
            ProdGadgetState::WaitingForWirelessCarPlayGadget => ProdGadgetState::WaitingForCar.into(),
            ProdGadgetState::WaitingForCar => {
                if tx_ready {
                    ProdGadgetState::WaitingForIPhone.into()
                } else {
                    ProdGadgetState::WaitingForCar.into()
                }
            }
            ProdGadgetState::WaitingForIPhone => waiting_for_iphone_next_state(tx_ready, rx_receiving, tx_transmitting).into(),
            ProdGadgetState::Running => running_next_state(rx_receiving, tx_transmitting).into(),
        }
    }
}

#[cfg(test)]
mod reconnect_gating_tests {
    use super::*;

    fn make_session() -> (ProdGadgetSession, catplay_util::mpsc::UnboundedReceiver<TxAdapterOp>) {
        let (tx, rx) = catplay_util::mpsc::unbounded();
        (ProdGadgetSession::new(tx), rx)
    }

    #[test]
    fn revocation_fences_old_callback_even_with_open_proxy_and_new_car() {
        let (old_car, _old_rx) = make_session();
        let old_callback = old_car.clone();
        assert!(old_callback.is_live());
        old_car.revoke();
        let (new_car, _new_rx) = make_session();
        assert!(new_car.is_live());
        assert!(!old_callback.is_live());
        assert!(!old_callback.proxy_tx.is_closed());
        assert!(!tx_is_ready(&Ok(CarPlayUsbClientGadgetStatus::WaitingForInvite)));
        assert!(tx_is_ready(&Ok(CarPlayUsbClientGadgetStatus::Transmitting)));
    }

    #[tokio::test]
    async fn receiver_factory_fences_created_and_future_sinks_on_car_revocation() {
        use catplay_carplay::carplay_rx::AirPlayReceiverSink;
        let (old_car, mut old_rx) = make_session();
        let factory = old_car.receiver_factory();
        let mut a = factory();
        let mut b = factory();
        assert!(a.on_record().await.is_ok());
        assert!(b.on_record().await.is_ok());
        let sources: Vec<_> = old_car.sources.lock().unwrap().iter().filter_map(|s| s.upgrade()).collect();
        assert_eq!(sources.len(), 2);
        assert!(!sources[0].same(&sources[1]));
        old_car.revoke();
        assert!(sources.iter().all(|s| s.retired()));
        assert!(old_car.sources.lock().unwrap().is_empty());
        let (new_car, _new_rx) = make_session();
        assert!(new_car.is_live());
        assert!(!old_car.proxy_tx.is_closed());
        assert!(a.on_record().await.is_err());
        assert!(b.on_initial_setup().await.is_err());
        assert!(factory().on_record().await.is_err());
        assert!(new_car.receiver_factory()().on_record().await.is_ok());

        // Existing sinks still send their independent disconnect tokens for
        // cleanup; the never-created rejected sink sends none.
        drop(a);
        drop(b);
        old_rx.sleep().await;
        let a = old_rx.take().unwrap();
        old_rx.sleep().await;
        let b = old_rx.take().unwrap();
        assert!(!a.source.same(&b.source));
        assert!(a.source.retired() && b.source.retired());
    }

    #[tokio::test]
    async fn prepared_shared_receivers_use_same_car_epoch_factory_offline() {
        use catplay_carplay::carplay_rx::sink::AirPlayEndpoint;
        use catplay_carplay_rx_gadget::{CarPlaySessionIdentity, PreparedWirelessReceivers, SharedWirelessReceiverSpec};
        use catplay_hap::HomekitStorageFile;
        use macaddr::MacAddr6;

        let (car, _rx) = make_session();
        let mac = |n| MacAddr6::new(2, 1, 2, 3, 4, n);
        let specs = (1u8..=2).map(|n| {
            let store = HomekitStorageFile::memory();
            store.add_paired(format!("00000000-0000-0000-0000-{n:012}").parse().unwrap(), [n;32]).unwrap();
            SharedWirelessReceiverSpec {
                peer: mac(n),
                identity: CarPlaySessionIdentity {
                    bt_mac: Some(mac(0)),
                    serial_number: format!("relay-test-{n}"),
                    ..Default::default()
                },
                homekit: store,
                mfi: None,
                endpoint: AirPlayEndpoint::new(5000 + u16::from(n), &format!("relay-{n}")).unwrap(),
                iface: "fake-interface".into(),
                network_mac: mac(n + 10),
                sink: Box::new(car.receiver_factory()),
            }
        }).collect();
        let mut group = PreparedWirelessReceivers::prepare("fake", mac(0), specs).unwrap();
        assert_eq!(group.len(), 2);
        assert!(!group.has_session(mac(1)));
        assert!(!group.has_session(mac(2)));
        car.revoke();
        assert!(group.remove(mac(1)).await);
        assert_eq!(group.len(), 1);
        group.shutdown().await;
        assert!(group.is_empty());
    }

    #[test]
    fn stale_transmitter_is_cleared_when_car_session_closes() {
        let (session, rx) = make_session();
        assert!(!stale_car_session(Some(&session)));
        assert!(car_session_alive(Some(&session)));
        drop(rx);
        assert!(stale_car_session(Some(&session)));
        assert!(!car_session_alive(Some(&session)));
        assert!(!car_session_alive(None));
    }

    #[test]
    fn two_sided_running_requires_rx_receiving_and_tx_transmitting() {
        assert_eq!(waiting_for_iphone_next_state(true, true, true), ProdGadgetState::Running);
        assert_eq!(waiting_for_iphone_next_state(true, true, false), ProdGadgetState::WaitingForIPhone);
        assert_eq!(waiting_for_iphone_next_state(true, false, true), ProdGadgetState::WaitingForIPhone);
        assert_eq!(waiting_for_iphone_next_state(false, true, true), ProdGadgetState::WaitingForCar);
        assert_eq!(running_next_state(true, true), ProdGadgetState::Running);
        assert_eq!(running_next_state(false, true), ProdGadgetState::WaitingForCar);
        assert_eq!(running_next_state(true, false), ProdGadgetState::WaitingForCar);
    }

    #[test]
    fn car_loss_transitions_running_back_to_waiting_for_car() {
        assert_eq!(running_next_state(true, false), ProdGadgetState::WaitingForCar);
        assert_eq!(running_next_state(false, false), ProdGadgetState::WaitingForCar);
    }

    #[test]
    fn normal_reconnect_waits_for_car_then_iphone_then_running() {
        assert_eq!(waiting_for_iphone_next_state(true, false, false), ProdGadgetState::WaitingForIPhone);
        assert_eq!(waiting_for_iphone_next_state(true, true, true), ProdGadgetState::Running);
        assert_eq!(running_next_state(false, true), ProdGadgetState::WaitingForCar);
    }

    #[test]
    fn closed_car_session_blocks_readiness_even_if_tx_state_is_transmitting() {
        let (session, rx) = make_session();
        assert!(car_session_alive(Some(&session)));
        drop(rx);
        let car_live = car_session_alive(Some(&session));
        let tx_ready = car_live && true;
        let tx_transmitting = car_live && true;
        assert_eq!(
            waiting_for_iphone_next_state(tx_ready, true, tx_transmitting),
            ProdGadgetState::WaitingForCar
        );
        assert_eq!(running_next_state(true, tx_transmitting), ProdGadgetState::WaitingForCar);
    }
}
