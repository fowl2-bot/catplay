use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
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
    AsyncShutdown, EventReconciler, EventSleeper, EventToken, Reconcilable, Reconciler, deadline_after, event_select, mpsc,
};
use log::{debug, error, info, warn};
use tokio::sync::Mutex as TokioMutex;

use crate::proxy_rpc::{CarManager, CarPlayRxSession, TxAdapter, TxAdapterOp};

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
}

pub struct ProdGadget {
    cfg: ProdGadgetConfig,
    status: Option<crate::status::StatusPublisher>,

    rx: Option<Reconciler<CarPlayWirelessGadget<CarPlayRxSession>>>,
    // rx_usb: Option<Reconciler<CarPlayUsbGadget<CarPlayRxSession>>>,
    tx: Option<Reconciler<CarPlayUsbClientGadget>>,
    pending_transmitter: Arc<TokioMutex<Option<TeardownGuard<AirPlayTransmitterImpl>>>>,

    last_tx: Arc<Mutex<Option<ProdGadgetSession>>>,
    burst_wakeups: bool,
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
    last_tx.is_some_and(|session| session.proxy_tx.is_closed())
}

fn car_session_alive(last_tx: Option<&ProdGadgetSession>) -> bool {
    last_tx.is_some_and(|session| !session.proxy_tx.is_closed())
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
        Reconciler::new(
            Self {
                cfg,
                status,
                // rx_usb: None,
                rx: None,
                tx: None,
                pending_transmitter: Default::default(),
                last_tx: Default::default(),
                burst_wakeups: false,
            },
            Ok(ProdGadgetState::Initial),
        )
    }
}

impl AsyncShutdown for ProdGadget {
    async fn shutdown(&mut self) {
        self.pending_transmitter.lock().await.take();

        if let Some(mut rx) = self.rx.take() {
            rx.shutdown().await;
        }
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
            self.last_tx.lock().unwrap().take();
            if let Some(rx) = self.rx.as_mut() {
                rx.child_mut().set_invites_blocked(true)
            };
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
        let _ = self.rx.reconcile().await;
        // let _ = self.rx_usb.reconcile().await;
        let _ = self.tx.reconcile().await;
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

        let Ok(_status) = prev.as_ref() else {
            let err = prev.err().unwrap();

            if update.elapsed() > Self::RESTART_DELAY {
                return LocalState::Initial.into();
            }

            return err.into();
        };

        let shared = AirPlayServerShared::new();

        if self.rx.is_none() {
            self.rx.replace(CarPlayWirelessGadget::new(
                self.cfg.homekit_rx.clone(),
                self.cfg.mfi.clone(),
                shared.clone(),
                &self.cfg.bt_name,
                &self.cfg.hci,
                &self.cfg.iface,
                &self.cfg.ssid,
                Some(&self.cfg.passphrase),
                self.cfg.wpa,
                self.cfg.channel,
                Some(&self.cfg.bt_cache_file),
                {
                    let car = self.last_tx.clone();

                    move || {
                        let Some(car) = car.lock().unwrap().clone() else {
                            return CarPlayRxSession::reject();
                        };
                        if car.proxy_tx.is_closed() {
                            return CarPlayRxSession::reject();
                        }

                        let sess = TxAdapter::new(car.proxy_tx.clone());
                        CarPlayRxSession::new(sess)
                    }
                },
            ));
        }

        if self.tx.is_none() {
            let gadget = CarPlayUsbClientGadget::new(
                "default",
                "aa:bb:cc:dd:ee:ff",
                self.cfg.udc_tx.as_deref(),
                self.cfg.homekit_tx.clone(),
                false,
            )
            .map_err(|err| LocalError::FailedToSetupUsbClient(err))?;
            self.tx.replace(gadget);
        }
        let mut pending_transmitter = self.pending_transmitter.lock().await;

        // Transmitter reached error status after successful handshake, but before being picked up by the receiver.
        if let Err(err) = pending_transmitter.reconcile().await {
            return Err(err)?;
        }

        let tx = self.tx.as_mut().unwrap();
        let rx = self.rx.as_mut().unwrap();
        if pending_transmitter.is_none()
            && let Some(transmitter) = tx.child_mut().pop_transmitter()
        {
            debug!("Got a transmitter");
            // pending_transmitter.replace(transmitter);

            let proxy_chan = mpsc::unbounded();
            let car_state = ProdGadgetSession { proxy_tx: proxy_chan.0 };

            let transmitter2 = CarManager::new_with_status(
                transmitter,
                proxy_chan.1,
                self.cfg.persist_dir.clone(),
                self.cfg.hci.clone(),
                self.status.clone(),
            );
            match transmitter2.await {
                Ok(manager) => {
                    manager.background();
                    self.last_tx.lock().unwrap().replace(car_state);
                }
                Err(err) => {
                    warn!("Failed to construct car transmitter session: {err:?}");
                }
            }
        }

        if stale_car_session(self.last_tx.lock().unwrap().as_ref()) {
            self.last_tx.lock().unwrap().take();
        }

        let car_live = car_session_alive(self.last_tx.lock().unwrap().as_ref());
        rx.child_mut().set_invites_blocked(!car_live);

        match _status {
            ProdGadgetState::Initial => ProdGadgetState::WaitingForUdc.into(),
            ProdGadgetState::WaitingForUdc => ProdGadgetState::WaitingForUsbTransmitterGadget.into(),
            ProdGadgetState::WaitingForUsbTransmitterGadget => ProdGadgetState::WaitingForWirelessCarPlayGadget.into(),
            ProdGadgetState::WaitingForWirelessCarPlayGadget => ProdGadgetState::WaitingForCar.into(),
            ProdGadgetState::WaitingForCar => {
                let tx_ready = car_live
                    && (matches!(
                        tx.state(),
                        Ok(CarPlayUsbClientGadgetStatus::Transmitting | CarPlayUsbClientGadgetStatus::TransmitterReadyForPickup)
                    ) || pending_transmitter.is_some());
                if tx_ready {
                    ProdGadgetState::WaitingForIPhone.into()
                } else {
                    ProdGadgetState::WaitingForCar.into()
                }
            }
            ProdGadgetState::WaitingForIPhone => {
                let tx_ready = car_live
                    && (matches!(
                        tx.state(),
                        Ok(CarPlayUsbClientGadgetStatus::Transmitting | CarPlayUsbClientGadgetStatus::TransmitterReadyForPickup)
                    ) || pending_transmitter.is_some());
                let rx_receiving = matches!(rx.state(), Ok(CarPlayWirelessGadgetState::Receiving));
                let tx_transmitting = car_live && matches!(tx.state(), Ok(CarPlayUsbClientGadgetStatus::Transmitting));

                waiting_for_iphone_next_state(tx_ready, rx_receiving, tx_transmitting).into()
            }
            ProdGadgetState::Running => {
                let still_transmitting = car_live && matches!(tx.state(), Ok(CarPlayUsbClientGadgetStatus::Transmitting));
                let still_receiving = matches!(rx.state(), Ok(CarPlayWirelessGadgetState::Receiving));

                running_next_state(still_receiving, still_transmitting).into()
            }
        }
    }
}

#[cfg(test)]
mod reconnect_gating_tests {
    use super::*;

    fn make_session() -> (ProdGadgetSession, catplay_util::mpsc::UnboundedReceiver<TxAdapterOp>) {
        let (tx, rx) = catplay_util::mpsc::unbounded();
        (ProdGadgetSession { proxy_tx: tx }, rx)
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
