use super::proxy_screen::ScreenProxyOp;
use crate::{
    airplay::{Authority, DisplayOwnership, DisplayPhase, Error as MirrorError},
    airplay_bridge::AuthenticatedMirrorBridge,
    proxy_rpc::OverlayPolicyDefault,
    ui::{UiRenderer, UiResult, UiState},
};
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    carplay_tx::TeardownGuard,
    screen::tx::{ScreenTransmitError, ScreenTransmitProxy, ScreenTransmitSink},
    video::EncodedVideoFrame,
};
use catplay_util::{EventReconciler, EventSleeper, EventToken, deadline, event_select, futures_xordered::FuturesOrdered, mpsc};
use futures::{FutureExt, future::BoxFuture};
use log::{debug, error, info, warn};
use std::{
    mem,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

pub struct OverlayManager {
    width: u32,
    height: u32,
    fps: u32,
    dpi: f32,
    persist_dir: Option<PathBuf>,
    lazy_screen: Option<TeardownGuard<ScreenTransmitProxy>>,
    display_ownership: DisplayOwnership,
    mirror_bridge: Option<AuthenticatedMirrorBridge>,

    overlay_render_queue: FuturesOrdered<BoxFuture<'static, UiResult<EncodedVideoFrame>>>,
    overlay_current: Option<UiState>,
    overlay_last_keyframe: Option<EncodedVideoFrame>,

    iphone_peer: Option<AirPlayReceiverHandleRef>,

    iphone_screen_rx: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>,
    iphone_screen_active: bool,

    renderer: Option<Arc<Mutex<UiRenderer>>>,

    policy: OverlayPolicyDefault,
    // stream_state: ResourceTransferType,
}

impl OverlayManager {
    pub fn new(width: u32, height: u32, fps: u32, dpi: f32, persist_dir: Option<PathBuf>, hci: &str) -> Self {
        Self {
            width,
            height,
            fps,
            dpi,
            persist_dir,

            overlay_render_queue: Default::default(),
            overlay_current: None,
            overlay_last_keyframe: None,

            iphone_peer: None,

            iphone_screen_rx: None,
            iphone_screen_active: false,

            renderer: None,

            policy: OverlayPolicyDefault::new(hci),
            lazy_screen: None,
            display_ownership: DisplayOwnership::default(),
            mirror_bridge: None,
        }
    }

    pub fn set_car_peer(&mut self, lazy_screen: TeardownGuard<ScreenTransmitProxy>) {
        if !self.normal_screen_allowed() {
            // A delayed normal SETUP completion is a conflict, not
            // permission to run two writers. Drop its teardown guard.
            self.revoke_mirror();
            drop(lazy_screen);
            return;
        }
        self.lazy_screen.replace(lazy_screen);
    }

    pub fn drop_car_peer(&mut self) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        self.lazy_screen.take()
    }

    pub fn has_car_peer(&mut self) -> bool {
        self.lazy_screen.is_some()
    }

    pub fn normal_screen_allowed(&self) -> bool {
        self.display_ownership.normal_allowed()
    }

    pub(super) fn mirror_phase(&self) -> DisplayPhase {
        self.display_ownership.phase()
    }
    pub(super) fn mirror_epoch(&self) -> u64 {
        self.display_ownership.epoch()
    }

    // Integration hooks for the actual CarManager transaction owner.
    // Not called by production negotiation yet. The caller must check
    // pending normal SETUP/TEARDOWN and obtain actual remote acknowledgments.
    pub fn reserve_mirror(&mut self, authority: Authority) -> Result<Option<TeardownGuard<ScreenTransmitProxy>>, MirrorError> {
        self.display_ownership.reserve(authority, Instant::now())?;
        self.clear_render_queue();
        self.reset_overlay();
        Ok(self.lazy_screen.take())
    }

    pub fn acknowledge_normal_drained(&mut self, epoch: u64) -> Result<(), MirrorError> {
        if self.lazy_screen.is_some() {
            self.revoke_mirror();
            return Err(MirrorError::Permission);
        }
        self.display_ownership.normal_drained(epoch, Instant::now())
    }

    pub fn install_mirror(&mut self, bridge: AuthenticatedMirrorBridge) -> Result<(), MirrorError> {
        if self.lazy_screen.is_some() || self.mirror_bridge.is_some() || bridge.terminal().is_some() {
            self.revoke_mirror();
            return Err(MirrorError::Permission);
        }
        self.display_ownership
            .activate(bridge.epoch(), Instant::now())?;
        self.mirror_bridge = Some(bridge);
        Ok(())
    }

    pub fn update_mirror_authority(&mut self, authority: Authority) -> Result<(), MirrorError> {
        let result = self.display_ownership.refresh(authority, Instant::now());
        if result.is_err() {
            if self.display_ownership.phase() == DisplayPhase::RestoreRequired {
                self.revoke_mirror();
            }
            return result;
        }
        if let Some(bridge) = self.mirror_bridge.as_mut() {
            if let Err(error) = bridge.update_authority(authority) {
                self.revoke_mirror();
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn revoke_mirror(&mut self) {
        if let Some(mut bridge) = self.mirror_bridge.take() {
            bridge.revoke();
        }
        self.display_ownership.revoke();
    }

    /// Caller must establish safe display restoration; a TCP FIN is not
    /// sufficient. Keep normal output blocked until this acknowledgment.
    pub fn acknowledge_mirror_restored(&mut self, epoch: u64) -> Result<(), MirrorError> {
        if self.mirror_bridge.is_some() {
            return Err(MirrorError::Permission);
        }
        self.display_ownership.restored(epoch)?;
        self.reset_overlay();
        Ok(())
    }

    fn poll_mirror(&mut self) {
        if self.display_ownership.tick(Instant::now()).is_err() {
            self.revoke_mirror();
            return;
        }
        if let Some(bridge) = self.mirror_bridge.as_mut() {
            if bridge.poll().is_err() || bridge.terminal().is_some() {
                self.revoke_mirror();
            }
        }
    }

    pub fn set_iphone_peer(&mut self, iphone: Option<AirPlayReceiverHandleRef>) {
        self.iphone_peer = iphone;
    }

    pub fn set_iphone_peer_screen(&mut self, screen: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>) {
        self.iphone_screen_rx = screen;
        self.iphone_screen_active = false;
        if let Some(peer) = self.iphone_peer.as_mut() {
            peer.request_keyframe();
        }
    }

    pub fn on_hid_interact(&mut self) -> bool {
        self.revoke_mirror();
        self.policy.on_hid_interact()
    }

    fn clear_render_queue(&mut self) {
        std::mem::take(&mut self.overlay_render_queue);
        self.release_renderer();
    }

    fn reset_overlay(&mut self) {
        self.overlay_current.take();
        self.overlay_last_keyframe.take();

        if let Some(iphone) = self.iphone_peer.as_mut() {
            iphone.request_keyframe();
        }
    }

    async fn reconcile_screen_iphone(&mut self) {
        let Some(op) = self.iphone_screen_rx.as_mut().and_then(|rx| rx.take()) else {
            return;
        };

        match op {
            ScreenProxyOp::IphoneFrame { frame, handle, consumed } => {
                if !self.normal_screen_allowed() || self.overlay_current.is_some() {
                    debug!("Dropping iPhone frame because another source owns the screen");
                    let _ = consumed.send(());
                    return;
                }

                let Some(lazy_screen) = self.lazy_screen.as_mut() else {
                    warn!("Dropping frame, no screen");
                    let _ = consumed.send(());
                    return;
                };

                let pts = frame.pts;
                match lazy_screen.push_frame(frame).await {
                    Err((ScreenTransmitError::NeedsKeyframe, _frame)) => {
                        warn!("Dropping iPhone delta frame, requesting a keyframe ASAP");
                        handle.request_keyframe();
                    }
                    Err((err, _frame)) => {
                        warn!("Sink rejected iPhone frame?: {err}");
                    }
                    Ok(()) => {
                        debug!("Proxied iPhone frame at pts = {}", pts);
                    }
                }
                let _ = consumed.send(());
            }
            ScreenProxyOp::IphoneStreamStart { .. } => self.iphone_screen_active = true,
            ScreenProxyOp::IphoneStreamFinish => self.iphone_screen_active = false,
            _ => {}
        }
    }

    async fn reconcile_overlay_frame(&mut self) {
        // If last overlay was rendered before SETUP, unglitch by sending a copy of the overlay keyframe
        // Check if we have a FIFO rendered frame to publish
        let Some(lazy_screen) = self.lazy_screen.as_mut() else {
            return;
        };

        if self.overlay_current.is_some()
            && let Some(mut keyframe) = self.overlay_last_keyframe.clone()
            && lazy_screen.needs_keyframe()
        {
            warn!("Repeating overlay keyframe");
            keyframe.pts = (Instant::now() + Duration::from_millis(75)).into();

            if let Err((err, _)) = lazy_screen.push_frame(keyframe).await {
                warn!("Sink rejected UI frame?: {err}");
                // TODO: critical
            }
        }

        // TODO dont use push_frame.await; queue instead
        match self.overlay_render_queue.take() {
            Some(Ok(mut frame)) => match self.overlay_current.is_some() {
                false => {
                    warn!("Dropped rendered overlay frame, because overlay is already disabled by now");
                }
                true => {
                    frame.pts = (Instant::now() + Duration::from_millis(75)).into();
                    self.overlay_last_keyframe.replace(frame.clone());

                    if let Err((err, _)) = lazy_screen.push_frame(frame).await {
                        warn!("Sink rejected UI frame?: {err}");
                        // TODO: critical
                    }
                }
            },
            Some(Err(err)) => error!("Failed to render overlay frame: {err}"),
            _ => {}
        }
    }

    async fn reconcile_overlay_next(&mut self) {
        self.policy.set_peer_state(self.peer_state());
        let _ = self.policy.reconcile().await;

        let overlay_next = self.policy.overlay();

        debug!("reconcile_overlay_next");
        match (self.overlay_current.clone(), overlay_next.clone()) {
            (None, None) => {
                // Overlay stays inactive
            }
            (Some(_), None) => {
                // Deactivate overlay and request iPhone keyframe
                self.clear_render_queue();
                self.reset_overlay();
            }
            (Some(old), Some(current)) if old == current => {
                // Overlay stays the same.
                // Consider repeating the keyframe or ticking the UI animation if needed.
                // self.overlay_current.unwrap().tick();
            }
            (_, Some(next)) => {
                // Something new to render
                self.push_overlay_queue(next);
            }
        }

        self.overlay_current = overlay_next.clone();
    }

    fn peer_state(&self) -> OverlayPeerState {
        match (self.iphone_peer.is_some(), self.iphone_screen_active) {
            (false, _) => OverlayPeerState::Unconnected,
            (true, false) => OverlayPeerState::ConnectedWithoutScreen,
            (true, true) => OverlayPeerState::Connected,
        }
    }

    fn push_overlay_queue(&mut self, next: UiState) {
        let renderer = self.init_renderer();
        let latency = Duration::from_millis(25);

        let task = async move {
            spawn_blocking(move || {
                let mut renderer = renderer.lock().unwrap();
                renderer.render_and_encode_frame(next, latency, false)
            })
            .await
            .unwrap()
        };

        if self.overlay_render_queue.len() >= 5 {
            error!("Overlay render queue overflowing, system too slow?");
            let _ = mem::take(&mut self.overlay_render_queue);
        }

        self.overlay_render_queue.push_back(task.boxed());
    }

    pub fn init_renderer(&mut self) -> Arc<Mutex<UiRenderer>> {
        if self.renderer.is_none() {
            let renderer = UiRenderer::new(self.width as _, self.height as _, self.fps, self.dpi, self.persist_dir.clone())
                .expect("failed to init renderer");
            self.renderer.replace(Arc::new(Mutex::new(renderer)));
            info!("Initialized UI renderer");
        }

        self.renderer.clone().unwrap()
    }

    pub fn release_renderer(&mut self) {
        if self.renderer.take().is_some() {
            info!("Released UI renderer");
        }
    }

    pub async fn reconcile(&mut self) {
        if !self.normal_screen_allowed() {
            // No rendering or potentially blocking legacy sink await.
            self.poll_mirror();
            self.reconcile_screen_iphone().await;
            return;
        }
        self.reconcile_overlay_frame().await;
        self.reconcile_overlay_next().await;
        self.reconcile_screen_iphone().await;
    }

    pub fn force_keyframe(&mut self) {
        if !self.normal_screen_allowed() {
            self.revoke_mirror();
            return;
        }
        if let Some(iphone) = self.iphone_peer.as_ref() {
            iphone.request_keyframe();
        } else if let Some(a) = self.lazy_screen.as_mut()
            && self.overlay_current.is_some()
            && let Some(mut last) = self.overlay_last_keyframe.clone()
        {
            warn!("Force keyframe: overlay frame");
            last.pts = (Instant::now() + Duration::from_millis(75)).into();
            let _ = a.push_frame(last.clone()).now_or_never();
        }
    }
}

impl EventSleeper for OverlayManager {
    async fn sleep(&mut self) -> Option<EventToken> {
        let interval = if self.normal_screen_allowed() { 200 } else { 10 };
        event_select!(
            self.policy,
            self.overlay_render_queue,
            self.iphone_screen_rx,
            deadline(Instant::now() + Duration::from_millis(interval))
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPeerState {
    Unconnected,
    Connected,
    ConnectedWithoutScreen,
}
pub trait OverlayPolicy: EventReconciler<Error = ()> + EventSleeper {
    fn set_peer_state(&mut self, state: OverlayPeerState);

    fn overlay(&mut self) -> Option<UiState>;

    fn on_hid_interact(&mut self) -> bool;
}
