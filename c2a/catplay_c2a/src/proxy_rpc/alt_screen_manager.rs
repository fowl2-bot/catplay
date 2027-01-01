use super::{overlay_manager::IDR_REARM_AFTER, proxy_screen::ScreenProxyOp};
use crate::idr_gate::{IdrAction, IdrGate, IdrState};
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    carplay_tx::TeardownGuard,
    screen::tx::{ScreenTransmitError, ScreenTransmitProxy, ScreenTransmitSink},
    video::EncodedVideoFrame,
};
use catplay_util::{Deadline, EventSleeper, EventToken, event_select, mpsc, oneshot};
use log::{debug, error, info, warn};
use std::time::{Duration, Instant};

/// Proxies the alt screen stream (for example, an instrument cluster) from the iPhone to the car.
///
/// Unlike the main screen, the alt screen is not arbitrated using modes and never shows an overlay. The stream towards the car is setup
/// when the iPhone sets up its alt screen stream, and torn down when the iPhone tears it down (or disconnects).
#[derive(Default)]
pub struct AltScreenManager {
    iphone_screen_rx: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>,
    /// UUID of the display the alt screen stream is meant for, used to request keyframes for this display only.
    uuid: Option<String>,
    car_screen: Option<TeardownGuard<ScreenTransmitProxy>>,
    pending_setup: Option<oneshot::Receiver<TeardownGuard<ScreenTransmitProxy>>>,
    /// Last iPhone keyframe received while the car SETUP was pending, so the car stream does not start with delta frames only.
    pending_keyframe: Option<EncodedVideoFrame>,
    /// Phone owning the current stream, known once it has sent its first op. Needed to re-request without frames.
    iphone_peer: Option<AirPlayReceiverHandleRef>,
    // Bounds the keyframe requests while the car stream waits for the iPhone's IDR.
    idr_gate: IdrGate,
    /// Earliest time a dropped delta frame may leave the fallback.
    idr_rearm_at: Option<Instant>,
}

impl AltScreenManager {
    /// Observation only: no SETUP/TEARDOWN or rendering side effects.
    pub(crate) fn status_state(&self) -> crate::status::DisplayState {
        use crate::status::DisplayState;
        if self.iphone_screen_rx.is_none() {
            DisplayState::Inactive
        } else if self.car_screen.is_some() {
            DisplayState::Active
        } else if self.pending_setup.is_some() {
            DisplayState::Negotiated
        } else {
            DisplayState::Inactive
        }
    }

    /// Start proxying a new iPhone alt screen stream, which completes once the car SETUP (see [Self::set_pending_setup]) completes.
    ///
    /// Returns the previous car stream, if any, which should be torn down.
    pub fn set_iphone_screen(
        &mut self,
        channel: mpsc::UnboundedReceiver<ScreenProxyOp>,
        uuid: Option<String>,
    ) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        self.iphone_screen_rx.replace(channel);
        self.uuid = uuid;
        self.iphone_peer.take();
        self.idr_gate.cancel();
        self.pending_keyframe.take();
        self.car_screen.take()
    }

    pub fn set_pending_setup(&mut self, pending_setup: oneshot::Receiver<TeardownGuard<ScreenTransmitProxy>>) {
        self.pending_setup.replace(pending_setup);
    }

    /// Stop proxying, for example because the iPhone has disconnected.
    ///
    /// Returns the car stream, if any, which should be torn down.
    pub fn reset(&mut self) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        self.iphone_screen_rx.take();
        self.uuid.take();
        self.iphone_peer.take();
        self.idr_gate.cancel();
        self.pending_setup.take();
        self.pending_keyframe.take();
        self.car_screen.take()
    }

    /// Ask the iPhone for a keyframe and start the bounded wait for it.
    fn begin_idr_wait(&mut self) {
        // Keyframes are requested per display, so there is nothing to wait for without a UUID.
        if self.iphone_peer.is_none() || self.uuid.is_none() {
            return;
        }
        let (_, action) = self.idr_gate.begin_switch(Instant::now());
        self.apply_idr_action(action);
    }

    fn apply_idr_action(&mut self, action: IdrAction) {
        match action {
            IdrAction::RequestKeyframe => {
                if let (Some(peer), Some(uuid)) = (self.iphone_peer.as_ref(), self.uuid.as_deref()) {
                    peer.request_display_keyframe(uuid);
                }
            }
            IdrAction::Fallback { reason } => {
                self.idr_rearm_at = Some(Instant::now() + IDR_REARM_AFTER);
                warn!(
                    "event=idr_fallback screen=alt idr_timeouts={} reason={reason:?}: no iPhone keyframe, pausing requests",
                    self.idr_gate.counters().idr_timeouts
                );
            }
            IdrAction::PassFrame | IdrAction::DropUntilIdr => {}
        }
    }

    /// Drive the retry and timeout even if the iPhone sends no frames.
    fn poll_idr_gate(&mut self, now: Instant) {
        if self.idr_gate.next_deadline().is_none() {
            return;
        }
        if self.car_screen.is_none() || self.iphone_screen_rx.is_none() || self.iphone_peer.is_none() {
            self.idr_gate.cancel();
        } else if let Some(action) = self.idr_gate.poll(now) {
            self.apply_idr_action(action);
        }
    }

    /// A delta frame was dropped because the car stream still needs an IDR.
    fn on_idr_missing(&mut self, now: Instant) {
        if self.uuid.is_none() {
            warn!("Cannot request alt screen keyframe without display UUID");
            return;
        }
        let action = match self.idr_gate.state() {
            IdrState::WaitingIdr { target_generation, .. } => self.idr_gate.on_frame(target_generation, false, now),
            IdrState::Fallback { .. } if self.idr_rearm_at.is_some_and(|at| now < at) => return,
            IdrState::Active | IdrState::Fallback { .. } => {
                warn!("Dropping iPhone alt screen delta frame, requesting a keyframe");
                self.idr_gate.begin_switch(now).1
            }
        };
        self.apply_idr_action(action);
    }

    /// The car stream accepted a frame, so its reference chain is intact again.
    fn on_idr_delivered(&mut self, is_idr: bool, now: Instant) {
        if let IdrState::WaitingIdr { target_generation, .. } = self.idr_gate.state() {
            // The result is moot: the frame is already queued towards the car.
            let _ = self.idr_gate.on_frame(target_generation, is_idr, now);
        }
        self.idr_gate.cancel();
    }

    /// Returns a car stream that is no longer needed, if any, which should be torn down.
    pub async fn reconcile(&mut self) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        self.poll_idr_gate(Instant::now());

        if let Some(os) = self.pending_setup.as_mut()
            && let Some(result) = os.take()
        {
            self.pending_setup.take();

            match result {
                Ok(mut screen) if self.iphone_screen_rx.is_some() => {
                    info!("Alt screen is ready to receive iPhone frames");

                    let mut started_on_keyframe = false;
                    if let Some(mut keyframe) = self.pending_keyframe.take() {
                        warn!("Repeating iPhone alt screen keyframe received during SETUP");
                        keyframe.pts = (Instant::now() + Duration::from_millis(75)).into();

                        match screen.push_frame(keyframe).await {
                            Ok(()) => started_on_keyframe = true,
                            Err((err, _frame)) => warn!("Sink rejected iPhone alt screen keyframe?: {err}"),
                        }
                    }

                    self.car_screen.replace(screen);
                    // A still picture sends nothing on its own, so the new car stream has to ask.
                    if !started_on_keyframe {
                        self.begin_idr_wait();
                    }
                }
                Ok(screen) => {
                    // The iPhone has torn down its alt screen while the car SETUP was pending.
                    return Some(screen);
                }
                Err(_) => error!("Alt screen SETUP did not complete, dropping iPhone alt screen frames"),
            }
        }

        let op = self.iphone_screen_rx.as_mut().and_then(|rx| rx.take())?;

        match op {
            ScreenProxyOp::IphoneFrame { frame, handle, consumed } => {
                self.iphone_peer = Some(handle);
                match self.car_screen.as_mut() {
                    None if frame.is_known_keyframe() => {
                        debug!("Holding iPhone alt screen keyframe until car alt screen is ready");
                        self.pending_keyframe.replace(frame);
                    }
                    None => debug!("Dropping iPhone alt screen frame, no car alt screen (yet)"),
                    Some(car_screen) => {
                        let is_idr = frame.is_known_keyframe();
                        match car_screen.push_frame(frame).await {
                            Err((ScreenTransmitError::NeedsKeyframe, _frame)) => self.on_idr_missing(Instant::now()),
                            Err((err, _frame)) => warn!("Sink rejected iPhone alt screen frame?: {err}"),
                            Ok(()) => self.on_idr_delivered(is_idr, Instant::now()),
                        }
                    }
                }
                let _ = consumed.send(());
            }
            ScreenProxyOp::IphoneStreamFinish => {
                info!("iPhone has finished its alt screen stream");
                self.iphone_screen_rx.take();
                self.iphone_peer.take();
                self.idr_gate.cancel();
                return self.car_screen.take();
            }
            ScreenProxyOp::IphoneStreamStart { handle } => {
                self.iphone_peer = Some(handle);
                // The car SETUP may have completed before the phone was known.
                if self.car_screen.is_some() {
                    self.begin_idr_wait();
                }
            }
            _ => {}
        }

        None
    }
}

impl EventSleeper for AltScreenManager {
    async fn sleep(&mut self) -> Option<EventToken> {
        let mut idr_wake = match self.idr_gate.next_deadline() {
            // Floor an overdue deadline so a gate nothing has polled yet cannot spin.
            Some(at) => Deadline::new(at.max(Instant::now() + Duration::from_millis(5))),
            None => Deadline::Never,
        };
        event_select!(self.iphone_screen_rx, self.pending_setup, idr_wake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{idr_gate::IdrTimeouts, proxy_rpc::overlay_manager::tests::Phone};
    use bytes::BytesMut;
    use catplay_carplay::{
        screen::tx::ScreenTransmitOp,
        video::{AvccConfig, AvccConfigExtended},
    };
    use catplay_util::notify::Notify;
    use futures::executor::block_on;
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    const UUID: &str = "b7e6c5a0-2222-4000-8000-000000000002";

    /// Car stream that sets `torn_down` once it is dropped, which is what triggers the TEARDOWN towards the car.
    fn car_screen(torn_down: &Arc<AtomicBool>) -> TeardownGuard<ScreenTransmitProxy> {
        let proxy = ScreenTransmitProxy::new(
            Duration::ZERO,
            Default::default(),
            Default::default(),
            Notify::new(),
            Notify::new(),
            1,
        );
        let torn_down = torn_down.clone();
        TeardownGuard::new(proxy, move || torn_down.store(true, Ordering::SeqCst))
    }

    /// Wait for the next event and reconcile it, like the event loop of the car manager does.
    fn step(manager: &mut AltScreenManager) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        block_on(async {
            manager.sleep().await;
            manager.reconcile().await
        })
    }

    #[test]
    fn completed_setup_is_kept_until_iphone_finishes() {
        let torn_down = Arc::new(AtomicBool::new(false));
        let mut manager = AltScreenManager::default();
        let (iphone_tx, iphone_rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel();

        assert!(
            manager
                .set_iphone_screen(iphone_rx, Some(UUID.into()))
                .is_none()
        );
        manager.set_pending_setup(setup_rx);
        assert_eq!(manager.status_state(), crate::status::DisplayState::Negotiated);

        let _ = setup_tx.send(car_screen(&torn_down));
        assert!(step(&mut manager).is_none());
        assert!(!torn_down.load(Ordering::SeqCst));
        assert_eq!(manager.status_state(), crate::status::DisplayState::Active);

        let _ = iphone_tx.unbounded_send(ScreenProxyOp::IphoneStreamFinish);
        let screen = step(&mut manager).expect("car screen should be returned for teardown");
        drop(screen);
        assert!(torn_down.load(Ordering::SeqCst));
        assert_eq!(manager.status_state(), crate::status::DisplayState::Inactive);
    }

    #[test]
    fn iphone_finishing_during_setup_returns_car_screen_for_teardown() {
        let torn_down = Arc::new(AtomicBool::new(false));
        let mut manager = AltScreenManager::default();
        let (iphone_tx, iphone_rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel();

        manager.set_iphone_screen(iphone_rx, Some(UUID.into()));
        manager.set_pending_setup(setup_rx);

        // The iPhone tears down its alt screen before the car SETUP has completed.
        let _ = iphone_tx.unbounded_send(ScreenProxyOp::IphoneStreamFinish);
        assert!(step(&mut manager).is_none());

        let _ = setup_tx.send(car_screen(&torn_down));
        let screen = step(&mut manager).expect("late car screen should be returned for teardown");
        drop(screen);
        assert!(torn_down.load(Ordering::SeqCst));
    }

    #[test]
    fn failed_setup_is_ignored() {
        let mut manager = AltScreenManager::default();
        let (iphone_tx, iphone_rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel::<TeardownGuard<ScreenTransmitProxy>>();

        manager.set_iphone_screen(iphone_rx, Some(UUID.into()));
        manager.set_pending_setup(setup_rx);

        // The car manager drops the sender when the car SETUP fails.
        drop(setup_tx);
        assert!(step(&mut manager).is_none());

        let _ = iphone_tx.unbounded_send(ScreenProxyOp::IphoneStreamFinish);
        assert!(step(&mut manager).is_none());
    }

    #[test]
    fn new_iphone_stream_returns_previous_car_screen() {
        let torn_down = Arc::new(AtomicBool::new(false));
        let mut manager = AltScreenManager::default();
        let (_iphone_tx, iphone_rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel();

        manager.set_iphone_screen(iphone_rx, Some(UUID.into()));
        manager.set_pending_setup(setup_rx);
        let _ = setup_tx.send(car_screen(&torn_down));
        assert!(step(&mut manager).is_none());

        let (_iphone_tx, iphone_rx) = mpsc::unbounded();
        assert!(
            manager
                .set_iphone_screen(iphone_rx, Some(UUID.into()))
                .is_some()
        );
    }

    #[test]
    fn reset_returns_car_screen_once() {
        let torn_down = Arc::new(AtomicBool::new(false));
        let mut manager = AltScreenManager::default();
        let (_iphone_tx, iphone_rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel();

        manager.set_iphone_screen(iphone_rx, Some(UUID.into()));
        manager.set_pending_setup(setup_rx);
        let _ = setup_tx.send(car_screen(&torn_down));
        assert!(step(&mut manager).is_none());

        assert!(manager.reset().is_some());
        assert!(manager.reset().is_none());
    }

    /// An alt screen manager with a ready car stream, waiting for the iPhone's first IDR.
    struct Cluster {
        manager: AltScreenManager,
        phone: Arc<Phone>,
        frames: mpsc::UnboundedSender<ScreenProxyOp>,
        car: Arc<Mutex<VecDeque<ScreenTransmitOp>>>,
    }

    impl Cluster {
        async fn new() -> Self {
            let phone = Phone::new();
            let car: Arc<Mutex<VecDeque<ScreenTransmitOp>>> = Default::default();
            let sink = ScreenTransmitProxy::new(
                Duration::ZERO,
                car.clone(),
                Default::default(),
                Notify::new(),
                Notify::new(),
                8,
            );
            let (frames, rx) = mpsc::unbounded();
            let (setup_tx, setup_rx) = oneshot::channel();
            let mut manager = AltScreenManager::default();
            manager.set_iphone_screen(rx, Some(UUID.into()));
            manager.set_pending_setup(setup_rx);
            let _ = frames.unbounded_send(ScreenProxyOp::IphoneStreamStart { handle: phone.clone() });
            let mut cluster = Self {
                manager,
                phone,
                frames,
                car,
            };
            cluster.step().await;
            let _ = setup_tx.send(TeardownGuard::new(sink, || {}));
            cluster.step().await;
            cluster
        }

        async fn step(&mut self) {
            self.manager.sleep().await;
            assert!(self.manager.reconcile().await.is_none());
        }

        async fn frame(&mut self, key: bool) {
            let frame = EncodedVideoFrame {
                pts: Instant::now().into(),
                width: 800,
                height: 480,
                data: BytesMut::from(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }][..]),
                config: Some(AvccConfigExtended {
                    hevc: false,
                    avcc: AvccConfig {
                        nal_size_len: 4,
                        sps_pps: vec![0, 0, 0, 1, 0x67],
                    },
                    video_latency: Duration::ZERO,
                    width: 800,
                    height: 480,
                    respect_timestamps: true,
                    view_rect: None,
                }),
                nal_offsets: None,
                is_keyframe: Some(key),
                header_buf: BytesMut::new(),
                chacha_tag_buf: BytesMut::new(),
            };
            let (consumed, _) = oneshot::channel();
            let _ = self.frames.unbounded_send(ScreenProxyOp::IphoneFrame {
                frame,
                handle: self.phone.clone(),
                consumed,
            });
            self.step().await;
        }

        fn requests(&self) -> usize {
            let requests = self.phone.display_keyframes.lock().unwrap();
            assert!(requests.iter().all(|uuid| uuid == UUID));
            requests.len()
        }

        fn timeouts(&self) -> u64 {
            self.manager.idr_gate.counters().idr_timeouts
        }

        fn car_frames(&self) -> usize {
            self.car.lock().unwrap().iter().filter(|op| op.is_frame()).count()
        }
    }

    #[tokio::test]
    async fn idr_wait_retries_once_then_times_out_without_spamming() {
        let start = Instant::now();
        let mut c = Cluster::new().await;
        assert_eq!(c.requests(), 1, "one request when the car stream becomes ready");
        for _ in 0..10 {
            c.frame(false).await;
        }
        assert_eq!(c.requests(), 1, "delta frames must not repeat the request");

        let ready = Instant::now();
        c.manager.poll_idr_gate(start + IdrTimeouts::DEFAULT_RETRY_AFTER - Duration::from_millis(1));
        assert_eq!(c.requests(), 1);
        c.manager.poll_idr_gate(ready + IdrTimeouts::DEFAULT_RETRY_AFTER);
        c.manager.poll_idr_gate(ready + IdrTimeouts::DEFAULT_RETRY_AFTER * 2);
        assert_eq!(c.requests(), 2);
        assert_eq!(c.timeouts(), 0);
    }

    #[tokio::test]
    async fn idr_timeout_falls_back_and_a_late_idr_recovers() {
        let mut c = Cluster::new().await;
        c.manager.poll_idr_gate(Instant::now() + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        assert!(matches!(c.manager.idr_gate.state(), IdrState::Fallback { .. }));
        assert_eq!(c.timeouts(), 1);
        assert_eq!(c.manager.idr_gate.next_deadline(), None);
        for _ in 0..10 {
            c.frame(false).await;
        }
        assert_eq!(c.requests(), 1);
        assert_eq!(c.car_frames(), 0);

        c.frame(true).await;
        c.frame(false).await;
        assert_eq!(c.car_frames(), 2);
        assert_eq!(c.manager.idr_gate.state(), IdrState::Active);
    }

    #[tokio::test]
    async fn idr_fallback_rearms_after_the_quiet_period() {
        let mut c = Cluster::new().await;
        let before = Instant::now();
        c.manager.poll_idr_gate(before + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        assert!(c.manager.idr_rearm_at.unwrap() >= before + IDR_REARM_AFTER);
        c.frame(false).await;
        assert_eq!(c.requests(), 1);
        c.manager.idr_rearm_at = Some(Instant::now());
        c.frame(false).await;
        c.frame(false).await;
        assert_eq!(c.requests(), 2);
        assert!(matches!(c.manager.idr_gate.state(), IdrState::WaitingIdr { .. }));
    }

    #[tokio::test]
    async fn valid_idr_resets_the_wait() {
        let mut c = Cluster::new().await;
        c.frame(true).await;
        assert_eq!(c.manager.idr_gate.state(), IdrState::Active);
        assert_eq!(c.manager.idr_gate.counters().idr_handoffs_ok, 1);
        c.manager.poll_idr_gate(Instant::now() + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        c.frame(false).await;
        assert_eq!(c.requests(), 1);
        assert_eq!(c.timeouts(), 0);
        assert_eq!(c.car_frames(), 2);
    }

    #[tokio::test]
    async fn a_silent_phone_cannot_hang_the_idr_wait() {
        let mut c = Cluster::new().await;
        c.manager.idr_gate = IdrGate::new(IdrTimeouts::new(Duration::from_millis(20), Duration::from_millis(60)).unwrap());
        c.manager.begin_idr_wait();
        tokio::time::timeout(Duration::from_secs(2), async {
            while c.manager.idr_gate.next_deadline().is_some() {
                c.step().await;
            }
        })
        .await
        .expect("the wait must end without frames");
        assert!(matches!(c.manager.idr_gate.state(), IdrState::Fallback { .. }));
        assert_eq!(c.timeouts(), 1);
    }

    #[tokio::test]
    async fn a_phone_learned_after_setup_still_gets_one_request() {
        let phone = Phone::new();
        let torn_down = Arc::new(AtomicBool::new(false));
        let (frames, rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel();
        let mut manager = AltScreenManager::default();
        manager.set_iphone_screen(rx, Some(UUID.into()));
        manager.set_pending_setup(setup_rx);
        // The car SETUP completes before the phone's first op is consumed.
        let _ = setup_tx.send(car_screen(&torn_down));
        manager.sleep().await;
        assert!(manager.reconcile().await.is_none());
        assert_eq!(manager.status_state(), crate::status::DisplayState::Active);
        assert!(phone.display_keyframes.lock().unwrap().is_empty());
        let _ = frames.unbounded_send(ScreenProxyOp::IphoneStreamStart { handle: phone.clone() });
        manager.sleep().await;
        manager.reconcile().await;
        assert_eq!(phone.display_keyframes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_keyframe_held_during_setup_needs_no_request() {
        let mut c = Cluster::new().await;
        let (frames, rx) = mpsc::unbounded();
        let (setup_tx, setup_rx) = oneshot::channel();
        drop(c.manager.set_iphone_screen(rx, Some(UUID.into())));
        c.manager.set_pending_setup(setup_rx);
        c.frames = frames;
        c.frame(true).await;
        let sink = ScreenTransmitProxy::new(Duration::ZERO, c.car.clone(), Default::default(), Notify::new(), Notify::new(), 8);
        let _ = setup_tx.send(TeardownGuard::new(sink, || {}));
        c.step().await;
        assert_eq!(c.car_frames(), 1);
        assert_eq!(c.requests(), 1, "only the request of the first stream");
        assert_eq!(c.manager.idr_gate.next_deadline(), None);
    }

    #[tokio::test]
    async fn teardown_cancels_the_idr_wait() {
        for teardown in 0..3 {
            let mut c = Cluster::new().await;
            match teardown {
                // Phone disconnect.
                0 => assert!(c.manager.reset().is_some()),
                // New phone stream.
                1 => assert!(c.manager.set_iphone_screen(mpsc::unbounded().1, Some(UUID.into())).is_some()),
                // Stream finished.
                _ => {
                    let _ = c.frames.unbounded_send(ScreenProxyOp::IphoneStreamFinish);
                    c.manager.sleep().await;
                    assert!(c.manager.reconcile().await.is_some());
                }
            }
            assert_eq!(c.manager.idr_gate.state(), IdrState::Active);
            assert_eq!(c.manager.idr_gate.next_deadline(), None);
            assert!(c.manager.iphone_peer.is_none());
            c.manager.poll_idr_gate(Instant::now() + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
            assert_eq!(c.requests(), 1);
            assert_eq!(c.timeouts(), 0);
        }
    }
}
