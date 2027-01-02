use super::proxy_screen::ScreenProxyOp;
use crate::{
    airplay::{Authority, CLIP_FPS, CLIP_HEIGHT, CLIP_WIDTH, DisplayOwnership, DisplayPhase, Error as MirrorError, IdleClip},
    airplay_bridge::AuthenticatedMirrorBridge,
    idr_gate::{IdrAction, IdrGate, IdrState},
    phone_picker::PhoneBridge,
    proxy_rpc::OverlayPolicyDefault,
    split_screen::{SplitBackendCapabilities, SplitFallbackReason, SplitRuntimeStatus, SplitScreenRuntime, SplitVideoBackend},
    ui::{
        UiRenderer, UiResult, UiState,
        native_dashboard::{
            controller::{Controller, SessionAction, SessionScreen},
            presentation::{Availability, PhoneState, Status},
            render_policy::{Completion, RenderPolicy, Ticket},
            theme::Theme,
        },
    },
};
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    carplay_tx::TeardownGuard,
    screen::tx::{ScreenTransmitError, ScreenTransmitProxy, ScreenTransmitSink},
    video::EncodedVideoFrame,
};
use catplay_fb::split_screen::{LayoutMode, SplitConfig, SplitLayout, SplitMode, WidgetId};
use catplay_util::{
    Deadline, EventReconciler, EventSleeper, EventToken, deadline, deadline_after, event_select, futures_xordered::FuturesOrdered, mpsc,
};
use futures::{FutureExt, future::BoxFuture};
use log::{debug, error, info, warn};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

const OVERLAY_REPEAT: Duration = Duration::from_millis(500);
/// Same presentation lead as the static overlay frames.
const FRAME_LEAD: Duration = Duration::from_millis(75);
/// A clip that falls this far behind is abandoned for the static screen.
const CLIP_STALL: Duration = Duration::from_millis(500);
/// How long the "continue on your phone" screen may stay up after the car confirmed.
const PAIRING_SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Quiet period after an IDR timeout before a dropped delta frame may start
/// another bounded attempt, so a lost request cannot blank the screen for good.
pub(super) const IDR_REARM_AFTER: Duration = Duration::from_secs(5);

/// One running preview. At most one picture is submitted per reconcile.
struct Playback {
    clip: Arc<IdleClip>,
    next: usize,
    /// Presentation time of picture 0. Moved forward after a late wakeup.
    start: Instant,
    /// When picture `next` is to be submitted, or when the last one ends.
    due: Instant,
}

/// Render-policy view key: theme, screen, effective split strip config and live
/// widget content fingerprint. Any visible change schedules a repaint.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OverlayRenderView {
    theme: Theme,
    state: UiState,
    split: Option<SplitConfig>,
    widget_fingerprint: u64,
}

pub struct OverlayManager {
    width: u32,
    height: u32,
    fps: u32,
    dpi: f32,
    persist_dir: Option<PathBuf>,
    lazy_screen: Option<TeardownGuard<ScreenTransmitProxy>>,
    display_ownership: DisplayOwnership,
    mirror_bridge: Option<AuthenticatedMirrorBridge>,

    // Never drop a running blocking encoder just to cancel presentation.
    overlay_render_queue: FuturesOrdered<BoxFuture<'static, (Ticket, UiResult<EncodedVideoFrame>)>>,
    render_policy: RenderPolicy<OverlayRenderView>,
    theme: Theme,
    #[cfg(test)]
    delivered_theme: Option<Theme>,
    render_epoch: u64,
    retry_after: Instant,
    overlay_current: Option<UiState>,
    overlay_last_keyframe: Option<EncodedVideoFrame>,
    next_overlay_repeat: Deadline,

    iphone_peer: Option<AirPlayReceiverHandleRef>,

    iphone_screen_rx: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>,
    iphone_screen_active: bool,
    iphone_chain_discontinuous: bool,
    // Bounds the keyframe requests while passthrough waits for the iPhone's IDR.
    idr_gate: IdrGate,
    idr_rearm_at: Instant,

    renderer: Option<Arc<Mutex<UiRenderer>>>,

    policy: OverlayPolicyDefault,
    dashboard: Option<Controller>,
    // The phone authority behind the picker. Absent: the picker is not offered.
    phones: Option<Arc<PhoneBridge>>,
    pairing: Option<(u64, catplay_bt::PairingRequest)>,
    pairing_generation: u64,
    // Car-side confirmation given: phone name and the time the guidance screen ends.
    pairing_setup: Option<(String, Instant)>,
    // Session home (Resume / Back to car) requested and not yet resolved.
    session_home: bool,
    // Opt-in idle clips; empty unless configured.
    clips: Vec<Arc<IdleClip>>,
    next_clip: usize,
    playback: Option<Playback>,
    // stream_state: ResourceTransferType,

    // Live split-screen request and capability/fault-guarded effective state.
    split: SplitScreenRuntime,
    split_config: SplitConfig,
    split_effective: SplitMode,
    split_fallback_reason: Option<SplitFallbackReason>,
    split_backend: Option<Box<dyn SplitVideoBackend>>,
    split_faulted: bool,
    split_logged: SplitRuntimeStatus,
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
            render_policy: RenderPolicy::new(0),
            theme: Theme::default(),
            #[cfg(test)]
            delivered_theme: None,
            render_epoch: 0,
            retry_after: Instant::now(),
            overlay_current: None,
            overlay_last_keyframe: None,
            next_overlay_repeat: Deadline::Never,

            iphone_peer: None,

            iphone_screen_rx: None,
            iphone_screen_active: false,
            iphone_chain_discontinuous: true,
            idr_gate: IdrGate::default(),
            idr_rearm_at: Instant::now(),

            renderer: None,

            policy: OverlayPolicyDefault::new(hci),
            dashboard: None,
            phones: None,
            pairing: None,
            pairing_generation: 0,
            pairing_setup: None,
            session_home: false,
            clips: Vec::new(),
            next_clip: 0,
            playback: None,
            lazy_screen: None,
            display_ownership: DisplayOwnership::default(),
            mirror_bridge: None,
            split: SplitScreenRuntime::new(SplitConfig::default(), width, height),
            split_config: SplitConfig::default(),
            split_effective: SplitMode::Off,
            split_fallback_reason: None,
            split_backend: None,
            split_faulted: false,
            split_logged: SplitRuntimeStatus::default(),
        }
    }

    pub fn set_car_peer(&mut self, lazy_screen: TeardownGuard<ScreenTransmitProxy>) {
        if !self.normal_screen_allowed() {
            self.revoke_mirror();
            drop(lazy_screen);
            return;
        }
        self.invalidate_overlay();
        self.lazy_screen.replace(lazy_screen);
        // A new car screen stream (e.g. after the reverse camera hands the screen back) only accepts a keyframe
        // first. On a still CarPlay screen the iPhone may send nothing new on its own, leaving the car screen blank
        // while audio plays, so ask it for a keyframe now.
        if self.iphone_peer.is_some() {
            info!("Car screen stream set up: asking the iPhone for a keyframe");
            self.begin_idr_wait();
        }
    }

    pub fn drop_car_peer(&mut self) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        self.invalidate_overlay();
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
        // Keep observing the actual blocking encoder until it completes.
        self.invalidate_overlay();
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
        if !self.normal_screen_allowed() && self.mirror_phase() != DisplayPhase::RestoreRequired {
            self.invalidate_overlay();
        }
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
        self.invalidate_overlay();
        self.begin_idr_wait();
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
        if iphone.is_some() && !self.normal_screen_allowed() {
            self.revoke_mirror();
        }
        // Before invalidation drops the cached static picture.
        self.stop_preview(true);
        self.invalidate_overlay();
        self.iphone_chain_discontinuous = true;
        // Projection starting or ending settles the setup guidance at once,
        // even if no reconcile ran while the phone was connected.
        if iphone.is_some() || self.iphone_peer.is_some() {
            self.pairing_setup = None;
        }
        self.iphone_peer = iphone;
        self.begin_idr_wait();
    }

    pub fn set_iphone_peer_screen(&mut self, screen: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>) {
        self.stop_preview(true);
        self.iphone_chain_discontinuous = true;
        self.iphone_screen_rx = screen;
        self.iphone_screen_active = false;
        self.idr_gate.cancel();
        self.begin_idr_wait();
    }

    pub fn set_dashboard(&mut self, dashboard: Option<Controller>) {
        self.dashboard = dashboard;
        self.sync_dashboard_layout();
    }

    /// Request a live split layout. Updates the in-memory runtime immediately;
    /// without a live backend for the requested mode the effective mode stays
    /// fullscreen passthrough and a fallback reason is recorded.
    pub fn set_split_config(&mut self, config: SplitConfig) {
        let _ = self.split.set_config(config, |_, _, _| {});
        self.split_config = config;
        self.reconcile_split_state();
        self.request_overlay_repaint();
    }

    /// Switch split mode programmatically, keeping the current widgets/strip.
    pub fn set_split_mode(&mut self, mode: SplitMode) {
        let mut config = self.split_config;
        config.mode = mode;
        if mode == SplitMode::Off {
            config.strip = None;
        } else if config.widgets.as_slice().is_empty() {
            config.widgets = WidgetId::ALL.into_iter().collect();
        }
        self.set_split_config(config);
    }

    /// Attach or detach the live split-screen video backend.
    pub fn set_split_backend(&mut self, backend: Option<Box<dyn SplitVideoBackend>>) {
        self.split_backend = backend;
        self.reconcile_split_state();
        self.request_overlay_repaint();
    }

    /// Record a runtime backend fault; any split falls back to fullscreen.
    pub fn report_split_fault(&mut self) {
        self.split_faulted = true;
        self.reconcile_split_state();
        self.request_overlay_repaint();
    }

    /// Clear a previously reported split fault and re-evaluate capabilities.
    pub fn clear_split_fault(&mut self) {
        self.split_faulted = false;
        self.reconcile_split_state();
        self.request_overlay_repaint();
    }

    pub fn split_status(&self) -> SplitRuntimeStatus {
        SplitRuntimeStatus {
            requested_mode: self.split_config.mode,
            effective_mode: self.split_effective,
            fallback_reason: self.split_fallback_reason,
        }
    }

    pub fn requested_mode(&self) -> SplitMode {
        self.split_config.mode
    }

    pub fn effective_mode(&self) -> SplitMode {
        self.split_effective
    }

    pub fn fallback_reason(&self) -> Option<SplitFallbackReason> {
        self.split_fallback_reason
    }

    pub fn split_layout(&self) -> &SplitLayout {
        self.split.layout()
    }

    #[cfg(test)]
    pub fn split_backend_capabilities(&self) -> Option<SplitBackendCapabilities> {
        self.split_backend
            .as_deref()
            .map(SplitVideoBackend::capabilities)
    }

    fn effective_split_widget_config(&self) -> Option<SplitConfig> {
        (self.split_effective != SplitMode::Off)
            .then_some(self.split_config)
            .filter(|config| config.mode != SplitMode::Off && !config.widgets.as_slice().is_empty())
    }

    fn render_view(&self, state: UiState) -> OverlayRenderView {
        let split = self.effective_split_widget_config();
        let widget_fingerprint = split
            .filter(|_| state.allows_split_widget_strip())
            .map_or(0, |config| crate::live_widget_fingerprint_for(&config));
        OverlayRenderView {
            theme: self.theme,
            state,
            split,
            widget_fingerprint,
        }
    }

    /// Queue a repaint for the current screen after a split/backend change.
    /// The split config reaches the worker through the render job; the async
    /// loop never blocks on the renderer mutex.
    fn request_overlay_repaint(&mut self) {
        if let Some(state) = self.overlay_current.clone() {
            let view = self.render_view(state);
            self.render_policy.request(self.render_epoch, view);
            self.clear_overlay_repeat_if_inactive();
        }
    }

    fn reconcile_split_state(&mut self) {
        let requested = self.split_config.mode;
        if requested == SplitMode::Off {
            self.split_faulted = false;
            let _ = self.split.clear_fault(|_, _, _| {});
            self.split_effective = SplitMode::Off;
            self.split_fallback_reason = None;
            self.log_split_transition();
            return;
        }

        let missing = match requested {
            SplitMode::Bottom => SplitFallbackReason::NoCompatibleBottomStripBackend,
            _ => SplitFallbackReason::NoDecoderCompositor,
        };
        let mut reason = if self.split_faulted {
            Some(SplitFallbackReason::BackendFault)
        } else {
            match self.split_backend.as_deref() {
                None => Some(missing),
                Some(backend) if !backend.healthy() => Some(SplitFallbackReason::BackendFault),
                Some(backend) => {
                    let caps = backend.capabilities();
                    let supported = match requested {
                        SplitMode::Side | SplitMode::Left => caps.nv12_compositor,
                        SplitMode::Bottom => caps.nv12_compositor || caps.bottom_strip_splice,
                        SplitMode::Off => true,
                    };
                    (!supported).then_some(missing)
                }
            }
        };
        if reason.is_none() && SplitLayout::compute(&self.split_config, self.width, self.height).mode() == LayoutMode::Fullscreen {
            reason = Some(SplitFallbackReason::LayoutFullscreen);
        }
        if reason.is_some() {
            let _ = self.split.report_fault(|_, _, _| {});
            self.split_effective = SplitMode::Off;
        } else {
            let _ = self.split.clear_fault(|_, _, _| {});
            self.split_effective = requested;
        }
        self.split_fallback_reason = reason;
        self.log_split_transition();
    }

    fn log_split_transition(&mut self) {
        let status = self.split_status();
        if self.split_logged == status {
            return;
        }
        self.split_logged = status;
        match (status.effective_mode, status.fallback_reason) {
            (SplitMode::Off, Some(reason)) => warn!(
                "event=split_mode_fallback requested={} effective={} fallback_reason={}",
                status.requested_mode.as_str(),
                status.effective_mode.as_str(),
                reason.as_str()
            ),
            _ => info!(
                "event=split_mode_transition requested={} effective={} fallback_reason={}",
                status.requested_mode.as_str(),
                status.effective_mode.as_str(),
                status
                    .fallback_reason
                    .map_or("none", SplitFallbackReason::as_str)
            ),
        }
    }

    fn sync_dashboard_layout(&mut self) {
        let (initial, applied) = match self.dashboard.as_mut() {
            Some(dashboard) => (dashboard.take_initial_layout(), dashboard.take_applied_layout()),
            None => (None, None),
        };
        if let Some(config) = initial {
            self.set_split_config(config);
        }
        if let Some(config) = applied {
            self.set_split_config(config);
        }
    }

    /// The next reconcile repaints the current screen. Nothing else changes: the
    /// shown frame stays valid for input, and the controller keeps focus and presses.
    pub fn set_night_mode(&mut self, night_mode: bool) {
        self.theme = Theme::from_night_mode(night_mode);
    }

    #[cfg(test)]
    pub fn theme(&self) -> Theme {
        self.theme
    }

    /// Theme of the frame the sink last accepted for the current screen.
    #[cfg(test)]
    pub fn delivered_theme(&self) -> Option<Theme> {
        self.render_policy.cached().and(self.delivered_theme)
    }

    /// Offered only when the car screen matches the clips and can keep their rate.
    pub fn set_idle_clips(&mut self, clips: Vec<Arc<IdleClip>>) {
        let compatible = (self.width, self.height) == (CLIP_WIDTH, CLIP_HEIGHT) && self.fps >= CLIP_FPS;
        self.clips = if compatible { clips } else { Vec::new() };
    }

    /// The current static picture was delivered and its presentation time passed.
    #[cfg(test)]
    pub fn static_visible(&self) -> bool {
        self.overlay_last_keyframe.as_ref().is_some_and(|f| f.pts.0 <= Instant::now())
    }

    #[cfg(test)]
    pub fn preview_playing(&self) -> bool {
        self.playback.is_some()
    }

    /// Starts the next clip over the idle About page that requested it.
    fn start_preview(&mut self) {
        let idle = self.playback.is_none()
            && self.normal_screen_allowed()
            && self.iphone_peer.is_none()
            && self.iphone_screen_rx.is_none()
            && !self.session_home
            && self.pairing_setup.is_none()
            && self.policy.pending_pairing().is_none()
            && self.policy.kernel_pairing_window() != Some(true)
            && self.overlay_last_keyframe.is_some()
            // Not while a theme repaint is pending.
            && self.render_policy.cached().is_some()
            && matches!(self.overlay_current, Some(UiState::NativeDashboard(_)));
        if !idle || self.clips.is_empty() {
            return;
        }
        let Some(sink) = self.lazy_screen.as_mut() else { return };
        sink.reset_reference_chain();
        let clip = self.clips[self.next_clip % self.clips.len()].clone();
        self.next_clip = self.next_clip.wrapping_add(1);
        let now = Instant::now();
        self.playback = Some(Playback {
            clip,
            next: 0,
            start: now,
            due: now,
        });
        self.next_overlay_repeat = Deadline::Never;
    }

    /// Whether the static repeat branch in `reconcile_overlay_frame` can
    /// consume `next_overlay_repeat` right now.
    fn overlay_repeat_active(&self) -> bool {
        self.playback.is_none()
            && self.normal_screen_allowed()
            && self.lazy_screen.is_some()
            && self.overlay_current.is_some()
            && self.render_policy.cached().is_some()
            && self.overlay_last_keyframe.is_some()
    }

    /// Arm the bounded repeat deadline only for an active repeat target;
    /// otherwise clear it so `sleep()` never polls a stale elapsed deadline.
    fn arm_overlay_repeat(&mut self) {
        self.next_overlay_repeat = if self.overlay_repeat_active() {
            deadline_after(OVERLAY_REPEAT)
        } else {
            Deadline::Never
        };
    }

    fn clear_overlay_repeat_if_inactive(&mut self) {
        if !self.overlay_repeat_active() {
            self.next_overlay_repeat = Deadline::Never;
        }
    }

    /// Ends a preview. With `handback` the cached static picture is submitted at
    /// once; if the sink cannot take it now, the next reconcile repeats it.
    pub fn stop_preview(&mut self, handback: bool) {
        if self.playback.take().is_none() {
            return;
        }
        let handback_pushed = if let Some(sink) = self.lazy_screen.as_mut() {
            sink.reset_reference_chain();
            if handback
                && self.overlay_current.is_some()
                && self.render_policy.cached().is_some()
                && let Some(mut frame) = self.overlay_last_keyframe.clone()
            {
                frame.pts = (Instant::now() + FRAME_LEAD).into();
                matches!(sink.push_frame(frame).now_or_never(), Some(Ok(())))
            } else {
                false
            }
        } else {
            false
        };
        // Only keep/arm a bounded repeat deadline when the repeat branch can
        // actually consume it; otherwise clear it so sleep() never polls a
        // stale elapsed deadline.
        if handback_pushed {
            self.arm_overlay_repeat();
        } else {
            self.next_overlay_repeat = Deadline::Never;
        }
        if handback && !handback_pushed {
            if let Some(state) = self.overlay_current.clone() {
                let view = self.render_view(state);
                self.render_policy.request(self.render_epoch, view);
                self.retry_after = Instant::now();
            }
        }
    }

    /// Submits the next due picture. Never waits for the sink.
    fn advance_preview(&mut self) {
        let now = Instant::now();
        let Some(playback) = self.playback.as_mut() else { return };
        if now < playback.due {
            return;
        }
        let Some(sink) = self.lazy_screen.as_mut().filter(|_| self.display_ownership.normal_allowed()) else {
            self.playback = None;
            return;
        };
        let late = now.duration_since(playback.due);
        // The clip has one IDR: any loss of the reference chain ends it.
        if playback.next >= playback.clip.len()
            || late >= CLIP_STALL
            || (playback.next > 0 && sink.needs_keyframe())
        {
            self.stop_preview(true);
            return;
        }
        if sink.is_full() {
            // Retry shortly; `due` is kept so a stuck sink reaches the stall limit.
            return;
        }
        // Delta pictures cannot be skipped, so shift the schedule instead of bursting.
        if late > IdleClip::offset(1) {
            playback.start += late;
            playback.due = now;
        }
        let pts = playback.start + IdleClip::offset(playback.next) + FRAME_LEAD;
        let Some(frame) = playback.clip.frame(playback.next, pts, Duration::from_millis(25)) else {
            self.stop_preview(true);
            return;
        };
        match sink.push_frame(frame).now_or_never() {
            Some(Ok(())) => {
                playback.next += 1;
                playback.due = playback.start + IdleClip::offset(playback.next);
            }
            _ => {
                warn!("Sink rejected idle clip picture, returning to the static screen");
                self.stop_preview(true);
            }
        }
    }

    pub fn set_phone_bridge(&mut self, bridge: Arc<PhoneBridge>) {
        self.phones = Some(bridge);
    }

    /// Hands a phone action chosen in the picker to the phone authority. The
    /// authority validates it again against its own current list.
    fn forward_phone_action(&mut self) {
        let (Some(dashboard), Some(bridge)) = (self.dashboard.as_mut(), self.phones.as_ref()) else {
            return;
        };
        if let Some(action) = dashboard.take_phone_action()
            && let Err(err) = bridge.submit(action)
        {
            debug!("Phone action not accepted: {err:?}");
        }
    }

    /// The negotiated touch device's uuid, if the dashboard negotiated one.
    pub fn touch_device_uuid(&self) -> Option<&str> {
        self.dashboard.as_ref().and_then(|d| d.touch_device_uuid())
    }

    pub fn dashboard_enabled(&self) -> bool {
        self.dashboard.is_some()
    }

    pub fn on_dashboard_hid(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, owns_screen: bool) -> bool {
        if !self.normal_screen_allowed() {
            self.revoke_mirror();
            return true;
        }
        let Some(dashboard) = self.dashboard.as_mut() else {
            return false;
        };
        if !owns_screen || self.lazy_screen.is_none() || self.iphone_peer.is_some() {
            dashboard.deactivate();
            self.pairing = None;
            return true;
        }
        if self.playback.is_some() {
            // The input that ends a preview does nothing else.
            if dashboard.preview_interrupted(uuid, report) {
                self.stop_preview(true);
            }
            return true;
        }
        match self.overlay_current.as_ref() {
            Some(UiState::NativePairing { token, .. }) => {
                let Some((bound, expected)) = self.pairing.as_ref() else {
                    return true;
                };
                if bound != token
                    || !self
                        .policy
                        .pending_pairing()
                        .is_some_and(|r| r.same_request(expected))
                {
                    dashboard.deactivate();
                    self.pairing = None;
                    return true;
                }
                if let Some(accept) = dashboard.pairing_input(*token, uuid, report, timestamp, Instant::now()) {
                    // Guide the user on only after the Bluetooth layer took the decision.
                    let resolved = self.policy.resolve_pairing(expected, accept);
                    if accept && resolved {
                        let device = expected.remote_name.clone().unwrap_or_default();
                        self.pairing_setup = Some((device, Instant::now() + PAIRING_SETUP_TIMEOUT));
                    }
                    self.pairing = None;
                    self.overlay_last_keyframe = None;
                    self.render_policy.hide(self.render_epoch);
                    self.clear_overlay_repeat_if_inactive();
                }
            }
            Some(UiState::NativePairingSetup { .. }) => {
                // Dismisses the guidance only: no pairing decision, no bond change.
                if self.pairing_setup.is_some()
                    && dashboard.setup_input(uuid, report, timestamp, Instant::now())
                {
                    self.pairing_setup = None;
                    self.overlay_last_keyframe = None;
                    self.render_policy.hide(self.render_epoch);
                    self.clear_overlay_repeat_if_inactive();
                }
            }
            Some(UiState::NativeDashboard(_) | UiState::NativePhones(_) | UiState::NativeLayoutDesigner(_))
                if matches!(self.policy.overlay(), Some(UiState::WaitingForConnection)) =>
            {
                let (open_pairing, preview, applied) = {
                    let now = Instant::now();
                    let open_pairing = dashboard.input(uuid, report, timestamp, now);
                    let preview = dashboard.take_preview();
                    let applied = dashboard.take_applied_layout();
                    (open_pairing, preview, applied)
                };
                if open_pairing {
                    self.policy.open_kernel_pairing();
                }
                self.forward_phone_action();
                if let Some(config) = applied {
                    self.set_split_config(config);
                }
                if preview {
                    self.start_preview();
                }
            }
            _ => dashboard.deactivate(),
        }
        true
    }

    /// Try to pause a live phone session on the native home screen. Returns
    /// false, leaving everything untouched, unless the car display and input
    /// are usable right now. Repeated calls while engaged are no-ops.
    pub fn enter_session_home(&mut self, owns_screen: bool) -> bool {
        if !self.session_home_allowed(owns_screen) {
            return false;
        }
        let Some(dashboard) = self.dashboard.as_mut() else {
            return false;
        };
        if !self.session_home {
            self.session_home = true;
            dashboard.activate_session();
            if !dashboard.session_engaged() {
                self.session_home = false;
                return false;
            }
        }
        true
    }

    fn session_home_allowed(&self, owns_screen: bool) -> bool {
        self.dashboard.is_some()
            && owns_screen
            && self.iphone_peer.is_some()
            && self.lazy_screen.is_some()
            && self.normal_screen_allowed()
            && self.policy.pending_pairing().is_none()
    }

    /// Car input must not reach the phone while the home screen is, or just was,
    /// on the display.
    pub fn captures_hid(&self) -> bool {
        self.session_home
            || matches!(
                self.overlay_current,
                Some(UiState::NativeSessionHome(_) | UiState::NativeSessionPage(_) | UiState::NativePhones(_))
            )
    }

    #[cfg(test)]
    pub fn session_screen_state(&self) -> Option<SessionScreen> {
        if !self.session_home {
            return None;
        }
        self.dashboard.as_ref().and_then(|d| d.session_screen())
    }

    #[cfg(test)]
    pub fn arm_pairing_setup(&mut self, device: &str, for_: Duration) {
        self.pairing_setup = Some((device.into(), Instant::now() + for_));
    }

    #[cfg(test)]
    pub fn pairing_setup_active(&self) -> bool {
        self.pairing_setup.is_some()
    }

    #[cfg(test)]
    pub fn overlay_state(&self) -> Option<UiState> {
        self.overlay_current.clone()
    }

    #[cfg(test)]
    pub fn setup_screen_visible(&self) -> bool {
        matches!(self.overlay_current, Some(UiState::NativePairingSetup { .. }))
            && self.dashboard.as_ref().is_some_and(|d| d.setup_was_presented())
    }

    #[cfg(test)]
    pub fn session_screen_visible(&self) -> bool {
        self.dashboard.as_ref().is_some_and(|d| d.session_was_presented())
    }

    /// Route one car HID report to the session home. Returns the chosen action once.
    pub fn on_session_hid(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>) -> Option<SessionAction> {
        if !self.session_home {
            return None;
        }
        let action = self
            .dashboard
            .as_mut()?
            .session_input(uuid, report, timestamp, Instant::now());
        self.forward_phone_action();
        if action.is_some() {
            self.session_home = false;
        }
        action
    }

    /// Abandon the session home without acting, e.g. the phone went away.
    pub fn leave_session_home(&mut self) {
        self.session_home = false;
        if let Some(dashboard) = self.dashboard.as_mut() {
            dashboard.deactivate();
        }
    }

    pub fn on_hid_interact(&mut self) -> bool {
        if !self.normal_screen_allowed() {
            self.revoke_mirror();
            return true;
        }
        // Legacy acceptance needs the exact valid prompt to be on the car display.
        if self
            .policy
            .pending_pairing()
            .is_some_and(|req| crate::proxy_rpc::overlay_default::pairing_code_valid(&req))
            && !self.pairing_prompt_shown()
        {
            return true;
        }
        self.policy.on_hid_interact()
    }

    fn pairing_prompt_shown(&mut self) -> bool {
        self.overlay_last_keyframe.is_some()
            && matches!(self.overlay_current, Some(UiState::Pairing { .. }))
            && self.overlay_current == self.policy.overlay()
    }

    fn invalidate_overlay(&mut self) {
        // No handback here: the sink may be leaving. Callers that keep it do it first.
        self.stop_preview(false);
        self.iphone_chain_discontinuous = true;
        self.idr_gate.cancel();
        self.render_epoch = self
            .render_epoch
            .checked_add(1)
            .expect("overlay epoch exhausted");
        self.render_policy.set_epoch(self.render_epoch);
        self.session_home = false;
        if let Some(dashboard) = self.dashboard.as_mut() {
            dashboard.deactivate();
        }
        self.pairing = None;
        self.overlay_current = None;
        self.overlay_last_keyframe = None;
        self.next_overlay_repeat = Deadline::Never;
        self.retry_after = Instant::now();
        // In-flight worker still owns its renderer; keep observing its completion.
        if self.overlay_render_queue.len() == 0 {
            self.release_renderer();
        }
    }

    fn retry_later(&mut self) {
        self.retry_after = Instant::now() + Duration::from_millis(200);
    }

    /// Ask the iPhone for a keyframe and start the bounded wait for it.
    fn begin_idr_wait(&mut self) {
        if let Some(peer) = self.iphone_peer.clone() {
            let (_, action) = self.idr_gate.begin_switch(Instant::now());
            self.apply_idr_action(action, &peer);
        }
    }

    fn apply_idr_action(&mut self, action: IdrAction, peer: &AirPlayReceiverHandleRef) {
        match action {
            IdrAction::RequestKeyframe => peer.request_keyframe(),
            IdrAction::Fallback { reason } => {
                self.idr_rearm_at = Instant::now() + IDR_REARM_AFTER;
                warn!(
                    "event=idr_fallback idr_timeouts={} reason={reason:?}: no iPhone keyframe, pausing requests",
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
        let wanted = self.normal_screen_allowed()
            && self.overlay_current.is_none()
            && self.lazy_screen.is_some()
            && self.iphone_screen_rx.is_some();
        match self.iphone_peer.clone() {
            Some(peer) if wanted => {
                if let Some(action) = self.idr_gate.poll(now) {
                    self.apply_idr_action(action, &peer);
                }
            }
            _ => self.idr_gate.cancel(),
        }
    }

    /// A delta frame was dropped because the car stream still needs an IDR.
    fn on_idr_missing(&mut self, peer: &AirPlayReceiverHandleRef, now: Instant) {
        let action = match self.idr_gate.state() {
            IdrState::WaitingIdr { target_generation, .. } => self.idr_gate.on_frame(target_generation, false, now),
            IdrState::Fallback { .. } if now < self.idr_rearm_at => return,
            IdrState::Active | IdrState::Fallback { .. } => {
                warn!("Dropping iPhone delta frame, requesting a keyframe");
                self.idr_gate.begin_switch(now).1
            }
        };
        self.apply_idr_action(action, peer);
    }

    /// The car stream accepted a frame, so its reference chain is intact again.
    fn on_idr_delivered(&mut self, is_idr: bool, now: Instant) {
        if let IdrState::WaitingIdr { target_generation, .. } = self.idr_gate.state() {
            // The result is moot: the frame is already queued towards the car.
            let _ = self.idr_gate.on_frame(target_generation, is_idr, now);
        }
        self.idr_gate.cancel();
    }

    async fn reconcile_screen_iphone(&mut self) {
        self.poll_idr_gate(Instant::now());
        let Some(op) = self.iphone_screen_rx.as_mut().and_then(|rx| rx.take()) else {
            return;
        };

        match op {
            ScreenProxyOp::IphoneFrame { frame, handle, consumed } => {
                if !self.normal_screen_allowed() || self.overlay_current.is_some() {
                    self.iphone_chain_discontinuous = true;
                    debug!("Dropping iPhone frame because another source owns the screen");
                    let _ = consumed.send(());
                    return;
                }

                let Some(lazy_screen) = self.lazy_screen.as_mut() else {
                    self.iphone_chain_discontinuous = true;
                    warn!("Dropping frame, no screen");
                    let _ = consumed.send(());
                    return;
                };

                if std::mem::take(&mut self.iphone_chain_discontinuous) {
                    lazy_screen.reset_reference_chain();
                }
                let pts = frame.pts;
                let is_idr = frame.is_known_keyframe();
                match lazy_screen.push_frame(frame).await {
                    Err((ScreenTransmitError::NeedsKeyframe, _frame)) => {
                        self.on_idr_missing(&handle, Instant::now());
                    }
                    Err((err, _frame)) => {
                        warn!("Sink rejected iPhone frame?: {err}");
                    }
                    Ok(()) => {
                        self.on_idr_delivered(is_idr, Instant::now());
                        debug!("Proxied iPhone frame at pts = {}", pts);
                    }
                }
                let _ = consumed.send(());
            }
            ScreenProxyOp::IphoneStreamStart { .. } => {
                self.iphone_chain_discontinuous = true;
                self.iphone_screen_active = true;
            }
            ScreenProxyOp::IphoneStreamFinish => {
                self.idr_gate.cancel();
                self.iphone_chain_discontinuous = true;
                self.iphone_screen_active = false;
            }
            _ => {}
        }
    }

    async fn reconcile_overlay_frame(&mut self) {
        // Drain even with no sink: otherwise a completed stale worker blocks future jobs.
        if let Some((ticket, result)) = self.overlay_render_queue.take() {
            let completion = self.render_policy.complete(ticket, result.is_ok());
            match (completion, result) {
                (Completion::Present, Ok(mut frame)) => {
                    if self.normal_screen_allowed()
                        && let Some(sink) = self.lazy_screen.as_mut()
                        && self.render_policy.can_present(ticket)
                    {
                        frame.pts = (Instant::now() + Duration::from_millis(75)).into();
                        match sink.push_frame(frame.clone()).await {
                            Ok(()) => {
                                if self.render_policy.delivered(ticket) {
                                    // The desired job carries this ticket, so it used this theme.
                                    #[cfg(test)]
                                    {
                                        self.delivered_theme = Some(self.theme);
                                    }
                                    let visible_at = frame.pts.0.max(Instant::now());
                                    self.overlay_last_keyframe = Some(frame);
                                    self.arm_overlay_repeat();
                                    if let Some(UiState::NativeDashboard(view)) = self.overlay_current
                                        && let Some(dashboard) = self.dashboard.as_mut()
                                    {
                                        dashboard.presented(view, visible_at);
                                    }
                                    if let Some(UiState::NativePhones(view)) = self.overlay_current.as_ref()
                                        && let Some(dashboard) = self.dashboard.as_mut()
                                    {
                                        dashboard.phones_presented(view, visible_at);
                                    }
                                    if let Some(UiState::NativeLayoutDesigner(view)) = self.overlay_current
                                        && let Some(dashboard) = self.dashboard.as_mut()
                                    {
                                        dashboard.designer_presented(&view, visible_at);
                                    }
                                    let session_screen = match self.overlay_current {
                                        Some(UiState::NativeSessionHome(view)) => Some(SessionScreen::Home(view)),
                                        Some(UiState::NativeSessionPage(view)) => Some(SessionScreen::Page(view)),
                                        _ => None,
                                    };
                                    if let Some(screen) = session_screen
                                        && let Some(dashboard) = self.dashboard.as_mut()
                                    {
                                        dashboard.session_presented(screen, visible_at);
                                    }
                                    if let Some(UiState::NativePairingSetup { .. }) = self.overlay_current
                                        && let Some(dashboard) = self.dashboard.as_mut()
                                    {
                                        dashboard.setup_presented(visible_at);
                                    }
                                    if let Some(UiState::NativePairing { token, .. }) = self.overlay_current
                                        && let Some(dashboard) = self.dashboard.as_mut()
                                    {
                                        // A submitted frame is not a hardware display ACK.
                                        dashboard.pairing_presented(token, visible_at);
                                    }
                                }
                            }
                            Err((err, _)) => {
                                warn!("Sink rejected UI frame: {err}");
                                self.render_policy.sink_failed(ticket);
                                self.retry_later();
                            }
                        }
                    } else {
                        self.render_policy.sink_failed(ticket);
                    }
                }
                (Completion::Retry, Err(err)) => {
                    error!("Failed to render overlay frame: {err}");
                    self.release_renderer();
                    self.retry_later();
                }
                (Completion::Discard, Err(_)) => {
                    // A superseded job may still have poisoned its renderer.
                    self.release_renderer();
                }
                _ => {}
            }
        }

        if self.playback.is_some() {
            // The clip owns the sink; no static repeats in between.
            self.next_overlay_repeat = Deadline::Never;
            self.advance_preview();
            return;
        }
        self.clear_overlay_repeat_if_inactive();
        if self.overlay_current.is_none() {
            if self.overlay_render_queue.len() == 0 {
                self.release_renderer();
            }
            return;
        }
        let now = Instant::now();
        if now < self.retry_after {
            // A backoff must not leave an elapsed repeat deadline polled by sleep().
            let due = match self.next_overlay_repeat {
                Deadline::SleepUntil(at) => at <= now,
                Deadline::Now => true,
                Deadline::Never => false,
            };
            if due {
                self.next_overlay_repeat = deadline(self.retry_after);
            }
            return;
        }
        if self.normal_screen_allowed()
            && let Some(sink) = self.lazy_screen.as_mut()
            && self.render_policy.cached().is_some()
            && let Some(mut frame) = self.overlay_last_keyframe.clone()
            && (sink.needs_keyframe() || matches!(self.next_overlay_repeat, Deadline::SleepUntil(at) if at <= Instant::now()))
        {
            self.next_overlay_repeat = deadline_after(OVERLAY_REPEAT);
            frame.pts = (Instant::now() + Duration::from_millis(75)).into();
            if let Err((err, _)) = sink.push_frame(frame).await {
                warn!("Sink rejected repeated UI frame: {err}");
                self.retry_later();
            }
        }
        self.schedule_overlay();
    }

    async fn reconcile_overlay_next(&mut self, owns_screen: bool, phone_state: Option<PhoneState>) {
        self.sync_dashboard_layout();
        self.policy.set_peer_state(self.peer_state());
        let _ = self.policy.reconcile().await;
        let mut next = if owns_screen && self.lazy_screen.is_some() {
            self.policy.overlay()
        } else {
            None
        };
        if self.session_home && !self.session_home_allowed(owns_screen) {
            info!("Session home no longer safe, returning the display");
            self.leave_session_home();
        }
        // Projection started, the phone is gone from the screen or time ran out.
        if self
            .pairing_setup
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until || self.iphone_peer.is_some() || !owns_screen || self.session_home)
        {
            self.pairing_setup = None;
        }
        if let Some(dashboard) = self.dashboard.as_mut() {
            if let Some(bridge) = self.phones.as_ref() {
                if self.session_home || matches!(next, Some(UiState::WaitingForConnection)) {
                    bridge.want();
                    dashboard.set_phones(bridge.snapshot());
                } else {
                    dashboard.set_phones(None);
                }
            }
            dashboard.set_status(Status {
                phone: phone_state.unwrap_or(if self.iphone_peer.is_some() {
                    PhoneState::Connected
                } else {
                    PhoneState::Disconnected
                }),
                bluetooth: match self.policy.pairing_agent_available() {
                    Some(true) => Availability::Ready,
                    Some(false) => Availability::Unavailable,
                    None => Availability::Unknown,
                },
                kernel_pairing_window: self.policy.kernel_pairing_window(),
                preview_available: !self.clips.is_empty() && self.lazy_screen.is_some(),
                projection: if self.iphone_screen_active {
                    Availability::Ready
                } else {
                    Availability::Inactive
                },
                ..Status::default()
            });
            if self.session_home {
                self.pairing = None;
                let phones = dashboard.phones_view();
                match dashboard.session_screen() {
                    _ if phones.is_some() => next = phones.map(UiState::NativePhones),
                    Some(SessionScreen::Home(view)) => next = Some(UiState::NativeSessionHome(view)),
                    Some(SessionScreen::Page(view)) => next = Some(UiState::NativeSessionPage(view)),
                    None => {
                        self.session_home = false;
                        next = None;
                    }
                }
            } else if matches!(next, Some(UiState::Pairing { .. })) && self.iphone_peer.is_none() {
                // A new request replaces the guidance for the previous one.
                self.pairing_setup = None;
                if let Some(request) = self
                    .policy
                    .pending_pairing()
                    .filter(crate::proxy_rpc::overlay_default::pairing_code_valid)
                {
                    if !self
                        .pairing
                        .as_ref()
                        .is_some_and(|(_, old)| old.same_request(&request))
                    {
                        self.pairing = self.pairing_generation.checked_add(1).map(|generation| {
                            self.pairing_generation = generation;
                            (generation, request)
                        });
                    }
                    if let Some((token, req)) = self.pairing.as_ref() {
                        dashboard.activate_pairing(*token);
                        next = Some(UiState::NativePairing {
                            token: *token,
                            device: req.remote_name.clone().unwrap_or_else(|| {
                                if self.policy.kernel_pairing_window().is_some() {
                                    req.remote_mac.clone()
                                } else {
                                    String::new()
                                }
                            }),
                            pin: if req.is_just_works() { None } else { Some(req.passkey) },
                        });
                    } else {
                        dashboard.deactivate();
                        next = None;
                    }
                } else {
                    self.pairing = None;
                    dashboard.deactivate();
                    next = None;
                }
            } else if let Some((device, _)) = self.pairing_setup.as_ref().filter(|_| {
                matches!(next, Some(UiState::WaitingForConnection)) && self.iphone_peer.is_none()
            }) {
                self.pairing = None;
                dashboard.activate_setup();
                next = Some(UiState::NativePairingSetup { device: device.clone() });
            } else {
                self.pairing = None;
                if matches!(next, Some(UiState::WaitingForConnection)) && self.iphone_peer.is_none() {
                    dashboard.activate_menu();
                    if let Some(view) = dashboard.view() {
                        next = Some(UiState::NativeDashboard(view));
                    } else if let Some(view) = dashboard.phones_view() {
                        next = Some(UiState::NativePhones(view));
                    } else if let Some(view) = dashboard.designer_view() {
                        next = Some(UiState::NativeLayoutDesigner(view));
                    }
                } else {
                    dashboard.deactivate();
                }
            }
        }
        if self.playback.is_some() {
            let pairing = self.policy.pending_pairing().is_some() || self.policy.kernel_pairing_window() == Some(true);
            let connecting = matches!(phone_state, Some(PhoneState::Connecting | PhoneState::Connected));
            if !owns_screen || pairing || connecting || self.iphone_peer.is_some() || self.overlay_current != next {
                self.stop_preview(owns_screen);
            }
        }
        if self.overlay_current != next {
            self.iphone_chain_discontinuous = true;
            self.overlay_last_keyframe = None;
            self.retry_after = Instant::now();
            match next.as_ref() {
                Some(state) => {
                    let view = self.render_view(state.clone());
                    self.render_policy.request(self.render_epoch, view);
                }
                None => {
                    self.render_policy.hide(self.render_epoch);
                    self.begin_idr_wait();
                }
            }
            self.overlay_current = next;
        } else if let Some(state) = next {
            // No-op unless the theme, split layout or live widget content changed.
            // The old frame stays on screen until replaced.
            let view = self.render_view(state);
            self.render_policy.request(self.render_epoch, view);
        }
        self.clear_overlay_repeat_if_inactive();
    }

    fn peer_state(&self) -> OverlayPeerState {
        match (self.iphone_peer.is_some(), self.iphone_screen_active) {
            (false, _) => OverlayPeerState::Unconnected,
            (true, false) => OverlayPeerState::ConnectedWithoutScreen,
            (true, true) => OverlayPeerState::Connected,
        }
    }

    fn schedule_overlay(&mut self) {
        if !self.normal_screen_allowed() || self.lazy_screen.is_none() || Instant::now() < self.retry_after {
            return;
        }
        let Some(job) = self.render_policy.next() else {
            return;
        };
        let renderer = self.init_renderer();
        let ticket = job.ticket;
        let view = job.view;
        let latency = Duration::from_millis(25);
        let task = async move {
            let result = spawn_blocking(move || {
                let mut renderer = renderer
                    .lock()
                    .map_err(|_| std::io::Error::other("overlay renderer poisoned"))?;
                renderer.set_theme(view.theme);
                renderer.set_split_widget_config(view.split);
                renderer.render_and_encode_frame(view.state, latency, false)
            })
            .await
            .unwrap_or_else(|err| Err(std::io::Error::other(err).into()));
            (ticket, result)
        };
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

    pub async fn reconcile(&mut self, owns_screen: bool, phone_state: Option<PhoneState>) {
        if self.split_config.mode != SplitMode::Off {
            self.reconcile_split_state();
        }
        if !self.normal_screen_allowed() {
            self.poll_mirror();
            // Reservation invalidates the normal epoch and removes its sink.
            // Drain any stale completion without dropping the running worker.
            self.reconcile_overlay_frame().await;
            self.reconcile_screen_iphone().await;
            return;
        }
        self.reconcile_overlay_next(owns_screen, phone_state).await;
        self.reconcile_overlay_frame().await;
        self.reconcile_screen_iphone().await;
    }

    pub fn force_keyframe(&mut self) {
        if !self.normal_screen_allowed() {
            self.revoke_mirror();
            return;
        }
        if self.playback.is_some() {
            // The clip has a single IDR, so only the static picture can answer.
            self.stop_preview(true);
            return;
        }
        if let Some(UiState::NativePairing { token, .. }) = self.overlay_current.as_ref()
            && !self.pairing.as_ref().is_some_and(|(bound, expected)| {
                bound == token
                    && self
                        .policy
                        .pending_pairing()
                        .is_some_and(|req| req.same_request(expected))
            })
        {
            return;
        }
        if let Some(UiState::NativeDashboard(view)) = self.overlay_current
            && (!matches!(self.policy.overlay(), Some(UiState::WaitingForConnection))
                || self.dashboard.as_ref().and_then(Controller::view) != Some(view))
        {
            return;
        }
        if let Some(UiState::NativePhones(view)) = self.overlay_current.as_ref()
            && !self.session_home
            && (!matches!(self.policy.overlay(), Some(UiState::WaitingForConnection))
                || self.dashboard.as_ref().and_then(Controller::phones_view).as_ref() != Some(view))
        {
            return;
        }
        if let Some(UiState::NativeLayoutDesigner(view)) = self.overlay_current
            && (!matches!(self.policy.overlay(), Some(UiState::WaitingForConnection))
                || self.dashboard.as_ref().and_then(Controller::designer_view) != Some(view))
        {
            return;
        }
        if let Some(iphone) = self.iphone_peer.as_ref()
            && !matches!(
                self.overlay_current,
                Some(UiState::NativeSessionHome(_) | UiState::NativeSessionPage(_) | UiState::NativePhones(_))
            )
        {
            iphone.request_keyframe();
        } else if self.lazy_screen.is_some()
            && self.overlay_current.is_some()
            && self.render_policy.cached().is_some()
            && let Some(mut last) = self.overlay_last_keyframe.clone()
        {
            warn!("Force keyframe: overlay frame");
            self.arm_overlay_repeat();
            last.pts = (Instant::now() + Duration::from_millis(75)).into();
            if let Some(sink) = self.lazy_screen.as_mut() {
                if !matches!(sink.push_frame(last).now_or_never(), Some(Ok(()))) {
                    self.retry_after = Instant::now();
                }
            }
        } else if self.lazy_screen.is_some()
            && let Some(state) = self.overlay_current.clone()
        {
            // A repaint may be pending (for example after a live widget
            // fingerprint or split change), which invalidates render_policy's
            // cached frame. Keep the keyframe request alive and let the next
            // encoded overlay frame, always an IDR, answer it promptly.
            warn!("Force keyframe: overlay repaint pending");
            let view = self.render_view(state);
            self.render_policy.request(self.render_epoch, view);
            self.retry_after = Instant::now();
            self.clear_overlay_repeat_if_inactive();
        }
    }
}

impl EventSleeper for OverlayManager {
    async fn sleep(&mut self) -> Option<EventToken> {
        if !self.overlay_repeat_active() {
            self.next_overlay_repeat = Deadline::Never;
        }
        let interval = if self.normal_screen_allowed() { 200 } else { 10 };
        let now = Instant::now();
        if now < self.retry_after {
            let due = match self.next_overlay_repeat {
                Deadline::SleepUntil(at) => at <= now,
                Deadline::Now => true,
                Deadline::Never => false,
            };
            if due {
                self.next_overlay_repeat = deadline(self.retry_after);
            }
        }
        let mut wake = now + Duration::from_millis(interval);
        if let Some(playback) = self.playback.as_ref() {
            // An overdue picture means the sink is full: poll, do not spin.
            wake = wake.min(playback.due.max(now + Duration::from_millis(5)));
        }
        if let Some(at) = self.idr_gate.next_deadline() {
            // Same floor as above, in case nothing has polled an overdue gate yet.
            wake = wake.min(at.max(now + Duration::from_millis(5)));
        }
        event_select!(
            self.policy,
            self.overlay_render_queue,
            self.iphone_screen_rx,
            self.next_overlay_repeat,
            deadline(wake)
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::idr_gate::{IdrCounters, IdrTimeouts};
    use async_trait::async_trait;
    use bytes::BytesMut;
    use catplay_carplay::{
        carplay_rx::{AirPlayReceiverHandle, sink::AirPlayReceiverHandleImpl},
        clock::{MediaClockBox, TimingServer},
        modes::{AirPlayModeState, AppState, ChangeModes, Resource},
        msg::{Command, HidDevice},
        rtsp_frame::{RtspError, RtspFuture, RtspResult},
        screen::tx::ScreenTransmitOp,
        video::{AvccConfig, AvccConfigExtended},
    };
    use catplay_util::{notify::Notify, oneshot};
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn test_view(state: UiState) -> OverlayRenderView {
        OverlayRenderView {
            theme: Theme::Night,
            state,
            split: None,
            widget_fingerprint: 0,
        }
    }

    /// Phone handle that only records keyframe requests.
    pub(in crate::proxy_rpc) struct Phone {
        inner: AirPlayReceiverHandleRef,
        keyframes: AtomicUsize,
        pub(in crate::proxy_rpc) display_keyframes: Mutex<Vec<String>>,
    }

    impl Phone {
        pub(in crate::proxy_rpc) fn new() -> Arc<Self> {
            let (_, clock) = TimingServer::new();
            let (tasks, _) = mpsc::unbounded();
            let (close, _) = mpsc::channel(1);
            let inner = Arc::new(AirPlayReceiverHandleImpl::new(None, clock, tasks, "lo", false, close));
            Arc::new(Self {
                inner,
                keyframes: AtomicUsize::new(0),
                display_keyframes: Default::default(),
            })
        }
    }

    #[async_trait]
    impl AirPlayReceiverHandle for Phone {
        fn media_clock(&self) -> MediaClockBox {
            self.inner.media_clock()
        }
        fn send_command(&self, cmd: Command) -> RtspResult<RtspFuture> {
            self.inner.send_command(cmd)
        }
        fn send_command_and_forget(&self, _cmd: Command) {}
        fn send_hid_report(&self, _ts: Instant, _device: &HidDevice, _report: &[u8]) {}
        fn send_iap2(&self, _csm: catplay_csm::decoder::CsmPacketBox) {}
        fn request_keyframe(&self) {
            self.keyframes.fetch_add(1, Ordering::SeqCst);
        }
        fn request_display_keyframe(&self, uuid: &str) {
            self.display_keyframes.lock().unwrap().push(uuid.into());
        }
        fn request_ui(&self, _url: &str) {}
        fn close(&self, _err: RtspError) {}
        fn iface(&self) -> &str {
            "lo"
        }
        fn is_wireless(&self) -> bool {
            true
        }
        async fn change_modes(&self, _modes: ChangeModes) -> RtspResult<AirPlayModeState> {
            Err(RtspError::NotSupported)
        }
        async fn change_resource_mode(&self, _resource: Resource) -> RtspResult<AirPlayModeState> {
            Err(RtspError::NotSupported)
        }
        async fn change_app_state(&self, _app_state: AppState) -> RtspResult<AirPlayModeState> {
            Err(RtspError::NotSupported)
        }
        fn is_car(&self) -> bool {
            false
        }
        fn is_mirroring(&self) -> bool {
            false
        }
    }

    /// An overlay manager passing an iPhone screen through to a car sink.
    struct Passthrough {
        overlay: OverlayManager,
        phone: Arc<Phone>,
        frames: mpsc::UnboundedSender<ScreenProxyOp>,
        car: Arc<Mutex<VecDeque<ScreenTransmitOp>>>,
    }

    impl Passthrough {
        fn new() -> Self {
            let phone = Phone::new();
            let car: Arc<Mutex<VecDeque<ScreenTransmitOp>>> = Default::default();
            let sink = ScreenTransmitProxy::new(Duration::ZERO, car.clone(), Default::default(), Notify::new(), Notify::new(), 8);
            let (frames, rx) = mpsc::unbounded();
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_car_peer(TeardownGuard::new(sink, || {}));
            overlay.set_iphone_peer(Some(phone.clone()));
            overlay.set_iphone_peer_screen(Some(rx));
            Self {
                overlay,
                phone,
                frames,
                car,
            }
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
            self.overlay.iphone_screen_rx.as_mut().unwrap().sleep().await;
            self.overlay.reconcile_screen_iphone().await;
        }

        fn requests(&self) -> usize {
            self.phone.keyframes.load(Ordering::SeqCst)
        }

        fn counters(&self) -> IdrCounters {
            self.overlay.idr_gate.counters()
        }

        /// Requests sent since the latest switch, ignoring the setup ones.
        fn since_switch(&self, setup: usize) -> usize {
            self.requests() - setup
        }

        fn car_frames(&self) -> usize {
            self.car.lock().unwrap().iter().filter(|op| op.is_frame()).count()
        }
    }

    #[tokio::test]
    async fn idr_wait_retries_once_then_times_out_without_spamming() {
        let mut p = Passthrough::new();
        let setup = p.requests() - 1;
        let start = Instant::now();
        for _ in 0..10 {
            p.frame(false).await;
        }
        assert_eq!(p.since_switch(setup), 1, "delta frames must not repeat the request");

        p.overlay.poll_idr_gate(start + IdrTimeouts::DEFAULT_RETRY_AFTER);
        p.overlay.poll_idr_gate(start + IdrTimeouts::DEFAULT_RETRY_AFTER * 2);
        assert_eq!(p.since_switch(setup), 2);

        p.overlay.poll_idr_gate(start + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        for _ in 0..10 {
            p.frame(false).await;
        }
        assert_eq!(p.since_switch(setup), 2);
        assert_eq!(p.counters().idr_timeouts, 1);
        assert_eq!(p.overlay.idr_gate.next_deadline(), None);
        assert_eq!(p.car_frames(), 0);

        // A late IDR still restores the picture.
        p.frame(true).await;
        p.frame(false).await;
        assert_eq!(p.car_frames(), 2);
        assert_eq!(p.overlay.idr_gate.state(), IdrState::Active);
    }

    #[tokio::test]
    async fn idr_fallback_rearms_after_the_quiet_period() {
        let mut p = Passthrough::new();
        p.overlay.poll_idr_gate(Instant::now() + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        let before = p.requests();
        p.frame(false).await;
        assert_eq!(p.requests(), before);
        p.overlay.idr_rearm_at = Instant::now();
        p.frame(false).await;
        p.frame(false).await;
        assert_eq!(p.requests(), before + 1);
        assert!(matches!(p.overlay.idr_gate.state(), IdrState::WaitingIdr { .. }));
    }

    #[tokio::test]
    async fn valid_idr_resets_the_wait() {
        let mut p = Passthrough::new();
        p.frame(false).await;
        p.frame(true).await;
        assert_eq!(p.overlay.idr_gate.state(), IdrState::Active);
        assert_eq!(p.overlay.idr_gate.next_deadline(), None);
        assert_eq!(p.counters().idr_handoffs_ok, 1);
        let before = p.requests();
        p.overlay.poll_idr_gate(Instant::now() + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        p.frame(false).await;
        assert_eq!(p.requests(), before);
        assert_eq!(p.counters().idr_timeouts, 0);
        assert_eq!(p.car_frames(), 2);
    }

    #[tokio::test]
    async fn a_silent_phone_cannot_hang_the_idr_wait() {
        let mut p = Passthrough::new();
        p.overlay.idr_gate = IdrGate::new(IdrTimeouts::new(Duration::from_millis(20), Duration::from_millis(60)).unwrap());
        p.overlay.begin_idr_wait();
        let before = p.requests();
        tokio::time::timeout(Duration::from_secs(2), async {
            while p.overlay.idr_gate.next_deadline().is_some() {
                p.overlay.sleep().await;
                p.overlay.reconcile_screen_iphone().await;
            }
        })
        .await
        .expect("the wait must end without frames");
        assert!(matches!(p.overlay.idr_gate.state(), IdrState::Fallback { .. }));
        assert!(p.requests() <= before + 1);
        assert_eq!(p.counters().idr_timeouts, 1);
    }

    #[tokio::test]
    async fn losing_the_screen_cancels_the_idr_wait() {
        let mut p = Passthrough::new();
        let before = p.requests();
        drop(p.overlay.drop_car_peer());
        p.overlay.poll_idr_gate(Instant::now() + IdrTimeouts::DEFAULT_HARD_TIMEOUT);
        assert_eq!(p.requests(), before);
        assert_eq!(p.counters().idr_timeouts, 0);
    }

    #[test]
    fn idle_clips_need_a_matching_screen() {
        let clip = Arc::new(IdleClip::parse(&crate::airplay::test_clip::stream(2)).unwrap());
        for (width, height, fps, kept) in [
            (800, 480, 24, 1),
            (800, 480, 60, 1),
            (800, 480, 20, 0),
            (1280, 720, 30, 0),
            (800, 481, 30, 0),
        ] {
            let mut overlay = OverlayManager::new(width, height, fps, 160.0, None, "unused");
            overlay.set_idle_clips(vec![clip.clone()]);
            assert_eq!(overlay.clips.len(), kept, "{width}x{height}@{fps}");
        }
    }

    #[test]
    fn native_dashboard_overlay_peer_invalidation_discards_running_work() {
        let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
        let state = UiState::Connecting {
            device: "fixture".into(),
            ticks: 0,
        };
        overlay
            .render_policy
            .request(overlay.render_epoch, test_view(state.clone()));
        overlay.overlay_current = Some(state.clone());
        let old = overlay.render_policy.next().unwrap();
        assert!(overlay.drop_car_peer().is_none());
        assert!(overlay.overlay_current.is_none());
        assert!(overlay.overlay_last_keyframe.is_none());
        overlay
            .render_policy
            .request(overlay.render_epoch, test_view(state));
        assert!(overlay.render_policy.next().is_none());
        assert_eq!(overlay.render_policy.complete(old.ticket, true), Completion::Discard);
        assert!(overlay.render_policy.next().is_some());
    }

    fn eligible(epoch: u64) -> Authority {
        Authority {
            epoch,
            observed_at: Instant::now(),
            eligibility: crate::airplay::Eligibility::Eligible,
        }
    }

    #[test]
    fn native_dashboard_mirror_reservation_retains_inflight_ticket() {
        let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
        let state = UiState::WaitingForConnection;
        overlay
            .render_policy
            .request(overlay.render_epoch, test_view(state.clone()));
        overlay.overlay_current = Some(state.clone());
        let old = overlay.render_policy.next().unwrap();
        assert!(overlay.reserve_mirror(eligible(1)).unwrap().is_none());
        assert!(!overlay.normal_screen_allowed());
        assert!(overlay.overlay_current.is_none());
        assert!(overlay.overlay_last_keyframe.is_none());
        assert_eq!(overlay.mirror_phase(), DisplayPhase::DrainingNormal);
        overlay.revoke_mirror();
        assert!(overlay.acknowledge_mirror_restored(2).is_err());
        assert!(!overlay.normal_screen_allowed());
        overlay.acknowledge_mirror_restored(1).unwrap();
        assert!(overlay.normal_screen_allowed());
        overlay
            .render_policy
            .request(overlay.render_epoch, test_view(state));
        // Even after restoration the old encoder has to finish before the
        // new generation gets a ticket.
        assert!(overlay.render_policy.next().is_none());
        assert_eq!(overlay.render_policy.complete(old.ticket, true), Completion::Discard);
        assert!(overlay.render_policy.next().is_some());
    }

    #[test]
    fn native_dashboard_hid_revokes_mirror_without_local_consent() {
        let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
        assert!(overlay.reserve_mirror(eligible(1)).unwrap().is_none());
        assert!(overlay.on_dashboard_hid("fixture", &[1, 0], Some(Instant::now()), true));
        assert_eq!(overlay.mirror_phase(), DisplayPhase::RestoreRequired);
        assert!(!overlay.normal_screen_allowed());
        assert!(overlay.on_dashboard_hid("fixture", &[0, 0], Some(Instant::now()), true));
        assert!(overlay.on_hid_interact());
        assert!(overlay.reserve_mirror(eligible(2)).is_err());
        overlay.acknowledge_mirror_restored(1).unwrap();
        assert!(overlay.normal_screen_allowed());
        assert!(!overlay.on_dashboard_hid("fixture", &[1, 0], Some(Instant::now()), true));
    }

    #[test]
    fn redundant_no_peer_update_keeps_pairing_setup_guidance() {
        let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
        let arm = |o: &mut OverlayManager| o.pairing_setup = Some(("Demo".into(), Instant::now() + PAIRING_SETUP_TIMEOUT));
        // A redundant "no peer" update must not end guidance for a phone that never connected.
        arm(&mut overlay);
        overlay.set_iphone_peer(None);
        assert!(overlay.pairing_setup.is_some());
    }

    mod split_switching {
        use super::*;
        use crate::split_screen::{SplitBackendCapabilities, SplitFallbackReason, SplitVideoBackend};
        use crate::ui::native_dashboard::{controller::Controller, designer::BUTTONS, layout::ROWS, presentation::DETAIL};
        use catplay_carplay::msg::Display;
        use catplay_fb::split_screen::{LayoutMode, SplitConfig, SplitMode};

        struct MockBackend {
            capabilities: SplitBackendCapabilities,
            healthy: bool,
        }

        impl MockBackend {
            fn compositor() -> Self {
                Self {
                    capabilities: SplitBackendCapabilities {
                        nv12_compositor: true,
                        bottom_strip_splice: false,
                    },
                    healthy: true,
                }
            }

            fn bottom_splice() -> Self {
                Self {
                    capabilities: SplitBackendCapabilities {
                        nv12_compositor: false,
                        bottom_strip_splice: true,
                    },
                    healthy: true,
                }
            }

            fn unhealthy() -> Self {
                Self {
                    capabilities: SplitBackendCapabilities {
                        nv12_compositor: true,
                        bottom_strip_splice: true,
                    },
                    healthy: false,
                }
            }
        }

        impl SplitVideoBackend for MockBackend {
            fn capabilities(&self) -> SplitBackendCapabilities {
                self.capabilities
            }

            fn healthy(&self) -> bool {
                self.healthy
            }
        }

        fn present_dashboard(overlay: &mut OverlayManager, t: &mut Instant) {
            *t += Duration::from_millis(5);
            let now = *t;
            if let Some(view) = overlay.dashboard.as_ref().unwrap().designer_view() {
                let dashboard = overlay.dashboard.as_mut().unwrap();
                dashboard.designer_presented(&view, now);
                overlay.overlay_current = Some(UiState::NativeLayoutDesigner(view));
            } else if let Some(view) = overlay.dashboard.as_ref().unwrap().view() {
                let dashboard = overlay.dashboard.as_mut().unwrap();
                dashboard.presented(view, now);
                overlay.overlay_current = Some(UiState::NativeDashboard(view));
            }
            *t += Duration::from_millis(5);
        }

        fn tap(overlay: &mut OverlayManager, t: &mut Instant, rect: crate::ui::native_dashboard::layout::Rect) {
            let x = ((u32::from(rect.x + rect.w / 2) * 800) / 1000) as u16;
            let y = ((u32::from(rect.y + rect.h / 2) * 480) / 1000) as u16;
            for down in [false, true, false] {
                *t += Duration::from_millis(1);
                let report = catplay_hid::TouchScreenSingleReport::new(down, x, y).to_bytes();
                assert!(overlay.on_dashboard_hid("dev", &report, Some(*t), true));
            }
        }

        fn designer_rig() -> (OverlayManager, Instant) {
            let display = Display {
                uuid: "main".into(),
                width_pixels: 800,
                height_pixels: 480,
                ..Default::default()
            };
            let descriptor: Vec<u8> = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
            let device = HidDevice {
                uuid: "dev".into(),
                display_uuid: "main".into(),
                hid_descriptor: descriptor.into(),
                ..Default::default()
            };
            let mut controller = Controller::negotiate(&display, &[device]).unwrap();
            controller.enable_layout_designer();
            controller.activate();
            let car: Arc<Mutex<VecDeque<ScreenTransmitOp>>> = Default::default();
            let sink = ScreenTransmitProxy::new(Duration::ZERO, car, Default::default(), Notify::new(), Notify::new(), 8);
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_car_peer(TeardownGuard::new(sink, || {}));
            overlay.set_dashboard(Some(controller));
            let mut t = Instant::now() - Duration::from_millis(500);
            present_dashboard(&mut overlay, &mut t);
            (overlay, t)
        }

        fn layout_controller(name: &str, body: &str) -> (Controller, std::path::PathBuf) {
            let dir = std::env::temp_dir().join(format!("catplay-overlay-layout-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("catplay.conf");
            std::fs::write(&path, body).unwrap();
            let display = Display {
                uuid: "main".into(),
                width_pixels: 800,
                height_pixels: 480,
                ..Default::default()
            };
            let descriptor: Vec<u8> = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
            let device = HidDevice {
                uuid: "dev".into(),
                display_uuid: "main".into(),
                hid_descriptor: descriptor.into(),
                ..Default::default()
            };
            let mut controller = Controller::negotiate(&display, &[device]).unwrap();
            controller.enable_layout_designer();
            controller.set_layout_config(path.clone());
            controller.activate();
            (controller, path)
        }

        fn open_and_apply(overlay: &mut OverlayManager, t: &mut Instant, preset_button: usize) {
            tap(overlay, t, DETAIL[2]);
            present_dashboard(overlay, t);
            assert!(
                overlay
                    .dashboard
                    .as_ref()
                    .unwrap()
                    .designer_view()
                    .is_some()
            );
            tap(overlay, t, BUTTONS[preset_button].0);
            present_dashboard(overlay, t);
            tap(overlay, t, BUTTONS[9].0);
        }

        #[test]
        fn loaded_initial_layout_reaches_overlay_manager_on_startup() {
            let (controller, path) = layout_controller(
                "startup",
                "[split_screen]\nsplit_mode = \"side\"\nsplit_widgets = \"clock,audio\"\n",
            );
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_dashboard(Some(controller));

            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Side);
            assert_eq!(status.effective_mode, SplitMode::Off);
            assert_eq!(status.fallback_reason, Some(SplitFallbackReason::NoDecoderCompositor));
            assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);

            // Startup handoff is single use: a later reconcile cannot overwrite
            // a live mode change with the saved file.
            overlay.set_split_mode(SplitMode::Off);
            overlay.sync_dashboard_layout();
            assert_eq!(overlay.requested_mode(), SplitMode::Off);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }

        #[test]
        fn loaded_initial_layout_uses_healthy_backend_when_attached() {
            let (controller, path) = layout_controller(
                "backend",
                "[split_screen]\nsplit_mode = \"side\"\nsplit_widgets = \"clock,audio\"\n",
            );
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));
            overlay.set_dashboard(Some(controller));

            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Side);
            assert_eq!(status.effective_mode, SplitMode::Side);
            assert_eq!(status.fallback_reason, None);
            assert_eq!(overlay.split_layout().mode(), LayoutMode::SideWidgets);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }

        #[test]
        fn layout_designer_apply_updates_requested_mode_immediately() {
            let (mut overlay, mut t) = designer_rig();
            assert_eq!(overlay.split_status().requested_mode, SplitMode::Off);

            tap(&mut overlay, &mut t, ROWS[2]);
            present_dashboard(&mut overlay, &mut t);
            open_and_apply(&mut overlay, &mut t, 1);

            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Side);
            // No live decoder/compositor is attached in production tests.
            assert_eq!(status.effective_mode, SplitMode::Off);
            assert_eq!(status.fallback_reason, Some(SplitFallbackReason::NoDecoderCompositor));
            assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);
            // Single-use handoff was consumed by the live runtime.
            assert_eq!(overlay.dashboard.as_mut().unwrap().take_applied_layout(), None);
        }

        #[test]
        fn layout_designer_apply_fullscreen_split_round_trip() {
            let (mut overlay, mut t) = designer_rig();
            tap(&mut overlay, &mut t, ROWS[2]);
            present_dashboard(&mut overlay, &mut t);

            open_and_apply(&mut overlay, &mut t, 1);
            assert_eq!(overlay.requested_mode(), SplitMode::Side);
            assert_eq!(overlay.effective_mode(), SplitMode::Off);
            assert_eq!(overlay.fallback_reason(), Some(SplitFallbackReason::NoDecoderCompositor));

            present_dashboard(&mut overlay, &mut t);
            open_and_apply(&mut overlay, &mut t, 3);
            assert_eq!(overlay.requested_mode(), SplitMode::Bottom);
            assert_eq!(overlay.effective_mode(), SplitMode::Off);
            assert_eq!(overlay.fallback_reason(), Some(SplitFallbackReason::NoCompatibleBottomStripBackend));

            present_dashboard(&mut overlay, &mut t);
            open_and_apply(&mut overlay, &mut t, 0);
            assert_eq!(overlay.split_status().requested_mode, SplitMode::Off);
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Off);
            assert_eq!(overlay.split_status().fallback_reason, None);
            assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);
            assert_eq!(
                overlay.split_layout().fullscreen_reason(),
                Some(catplay_fb::split_screen::FullscreenReason::Disabled)
            );
        }

        #[tokio::test]
        async fn layout_designer_split_without_backend_still_passes_iphone_frames() {
            let mut p = Passthrough::new();
            p.overlay
                .set_split_config(SplitConfig::parse("side", "clock,audio"));
            assert_eq!(p.overlay.requested_mode(), SplitMode::Side);
            assert_eq!(p.overlay.effective_mode(), SplitMode::Off);
            assert_eq!(p.overlay.fallback_reason(), Some(SplitFallbackReason::NoDecoderCompositor));

            p.frame(true).await;
            p.frame(false).await;
            assert_eq!(p.car_frames(), 2);
        }

        #[test]
        fn layout_designer_split_round_trip_without_backend_keeps_fullscreen_passthrough() {
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");

            for (mode, expected) in [
                (SplitMode::Side, SplitFallbackReason::NoDecoderCompositor),
                (SplitMode::Left, SplitFallbackReason::NoDecoderCompositor),
                (SplitMode::Bottom, SplitFallbackReason::NoCompatibleBottomStripBackend),
            ] {
                overlay.set_split_mode(mode);
                let status = overlay.split_status();
                assert_eq!(status.requested_mode, mode);
                assert_eq!(status.effective_mode, SplitMode::Off);
                assert_eq!(status.fallback_reason, Some(expected));
                assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);
            }

            overlay.set_split_mode(SplitMode::Off);
            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Off);
            assert_eq!(status.effective_mode, SplitMode::Off);
            assert_eq!(status.fallback_reason, None);
            assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);
            assert_eq!(
                overlay.split_layout().fullscreen_reason(),
                Some(catplay_fb::split_screen::FullscreenReason::Disabled)
            );
        }

        #[test]
        fn layout_designer_split_round_trip_with_mock_compositor() {
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));

            overlay.set_split_config(SplitConfig::parse("side", "clock,audio"));
            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Side);
            assert_eq!(status.effective_mode, SplitMode::Side);
            assert_eq!(status.fallback_reason, None);
            assert_eq!(overlay.split_layout().mode(), LayoutMode::SideWidgets);

            overlay.set_split_config(SplitConfig::parse("bottom", "clock"));
            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Bottom);
            assert_eq!(status.effective_mode, SplitMode::Bottom);
            assert_eq!(status.fallback_reason, None);
            assert_eq!(overlay.split_layout().mode(), LayoutMode::BottomWidgets);

            // A fault falls back immediately without clearing the request.
            overlay.report_split_fault();
            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Bottom);
            assert_eq!(status.effective_mode, SplitMode::Off);
            assert_eq!(status.fallback_reason, Some(SplitFallbackReason::BackendFault));
            assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);

            overlay.clear_split_fault();
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Bottom);
            assert_eq!(overlay.split_status().fallback_reason, None);

            // Detaching the backend also falls back; reattaching restores it.
            overlay.set_split_backend(None);
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Off);
            assert_eq!(
                overlay.split_status().fallback_reason,
                Some(SplitFallbackReason::NoCompatibleBottomStripBackend)
            );
            overlay.set_split_backend(Some(Box::new(MockBackend::unhealthy())));
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Off);
            assert_eq!(overlay.split_status().fallback_reason, Some(SplitFallbackReason::BackendFault));
            overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Bottom);

            overlay.set_split_config(SplitConfig::default());
            let status = overlay.split_status();
            assert_eq!(status.requested_mode, SplitMode::Off);
            assert_eq!(status.effective_mode, SplitMode::Off);
            assert_eq!(status.fallback_reason, None);
            assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);
        }

        #[test]
        fn split_to_fullscreen_schedules_a_repaint() {
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));
            overlay.overlay_current = Some(UiState::WaitingForConnection);

            let side = SplitConfig::parse("side", "clock,audio");
            overlay.set_split_config(side);
            let first = overlay
                .render_policy
                .next()
                .expect("split enable schedules a render");
            assert_eq!(first.view.split, Some(side));
            assert_eq!(first.view.state, UiState::WaitingForConnection);
            assert_eq!(overlay.render_policy.complete(first.ticket, true), Completion::Present);
            assert!(overlay.render_policy.delivered(first.ticket));
            assert!(overlay.render_policy.cached().is_some());

            overlay.set_split_config(SplitConfig::default());
            assert_eq!(overlay.effective_mode(), SplitMode::Off);
            assert!(
                overlay.render_policy.cached().is_none(),
                "returning to fullscreen must invalidate the strip frame"
            );
            let second = overlay
                .render_policy
                .next()
                .expect("Split -> Fullscreen must schedule a repaint");
            assert_eq!(second.view.split, None);
            assert_eq!(second.view.state, UiState::WaitingForConnection);
        }

        #[test]
        fn live_widget_fingerprint_change_schedules_a_repaint() {
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));
            overlay.overlay_current = Some(UiState::WaitingForConnection);
            overlay.set_split_config(SplitConfig::parse("side", "clock"));

            let first = overlay
                .render_policy
                .next()
                .expect("split enable schedules a render");
            assert_ne!(first.view.widget_fingerprint, 0);
            assert_eq!(overlay.render_policy.complete(first.ticket, true), Completion::Present);
            assert!(overlay.render_policy.delivered(first.ticket));

            let mut changed = first.view.clone();
            changed.widget_fingerprint = changed.widget_fingerprint.wrapping_add(1);
            assert!(overlay.render_policy.request(overlay.render_epoch, changed));
            assert!(overlay.render_policy.cached().is_none());
            assert!(
                overlay.render_policy.next().is_some(),
                "a widget content fingerprint change must schedule a repaint"
            );
        }

        #[test]
        fn bottom_strip_splice_backend_supports_only_bottom_mode() {
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_split_backend(Some(Box::new(MockBackend::bottom_splice())));

            overlay.set_split_config(SplitConfig::parse("side", "clock"));
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Off);
            assert_eq!(
                overlay.split_status().fallback_reason,
                Some(SplitFallbackReason::NoDecoderCompositor)
            );

            overlay.set_split_config(SplitConfig::parse("bottom", "clock"));
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Bottom);
            assert_eq!(overlay.split_status().fallback_reason, None);

            overlay.set_split_config(SplitConfig::parse("left", "clock"));
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Off);
            assert_eq!(
                overlay.split_status().fallback_reason,
                Some(SplitFallbackReason::NoDecoderCompositor)
            );
        }

        #[test]
        fn production_backend_keeps_fallback_without_capabilities_and_activates_when_enabled() {
            use crate::split_screen::ProductionSplitBackend;

            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_split_backend(Some(Box::new(ProductionSplitBackend::from_runtime())));
            for (mode, expected) in [
                (SplitMode::Side, SplitFallbackReason::NoDecoderCompositor),
                (SplitMode::Left, SplitFallbackReason::NoDecoderCompositor),
                (SplitMode::Bottom, SplitFallbackReason::NoCompatibleBottomStripBackend),
            ] {
                overlay.set_split_mode(mode);
                let status = overlay.split_status();
                assert_eq!(status.requested_mode, mode);
                assert_eq!(status.effective_mode, SplitMode::Off);
                assert_eq!(status.fallback_reason, Some(expected));
                assert_eq!(overlay.split_layout().mode(), LayoutMode::Fullscreen);
            }

            // A verified NV12 compositor enables every split direction.
            overlay.set_split_backend(Some(Box::new(ProductionSplitBackend::with_capabilities(
                SplitBackendCapabilities {
                    nv12_compositor: true,
                    bottom_strip_splice: false,
                },
            ))));
            for (mode, layout) in [
                (SplitMode::Side, LayoutMode::SideWidgets),
                (SplitMode::Left, LayoutMode::SideWidgets),
                (SplitMode::Bottom, LayoutMode::BottomWidgets),
            ] {
                overlay.set_split_mode(mode);
                let status = overlay.split_status();
                assert_eq!(status.effective_mode, mode);
                assert_eq!(status.fallback_reason, None);
                assert_eq!(overlay.split_layout().mode(), layout);
            }

            // A verified bottom-strip splice enables Bottom only.
            overlay.set_split_backend(Some(Box::new(ProductionSplitBackend::with_capabilities(
                SplitBackendCapabilities {
                    nv12_compositor: false,
                    bottom_strip_splice: true,
                },
            ))));
            overlay.set_split_mode(SplitMode::Bottom);
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Bottom);
            assert_eq!(overlay.split_status().fallback_reason, None);
            overlay.set_split_mode(SplitMode::Side);
            assert_eq!(overlay.split_status().effective_mode, SplitMode::Off);
            assert_eq!(
                overlay.split_status().fallback_reason,
                Some(SplitFallbackReason::NoDecoderCompositor)
            );
        }

        #[tokio::test]
        async fn force_keyframe_keeps_pending_overlay_repaint_prompt() {
            let car: Arc<Mutex<VecDeque<ScreenTransmitOp>>> = Default::default();
            let sink = ScreenTransmitProxy::new(Duration::ZERO, car, Default::default(), Notify::new(), Notify::new(), 8);
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_car_peer(TeardownGuard::new(sink, || {}));
            overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));
            overlay.overlay_current = Some(UiState::WaitingForConnection);
            overlay.set_split_config(SplitConfig::parse("side", "clock"));
            let first = overlay
                .render_policy
                .next()
                .expect("split enable schedules a render");
            assert_eq!(overlay.render_policy.complete(first.ticket, true), Completion::Present);
            assert!(overlay.render_policy.delivered(first.ticket));

            // Changing the split invalidates the presented frame while its
            // replacement is still pending, so cached() is None here.
            overlay.set_split_config(SplitConfig::parse("side", "media"));
            assert!(overlay.render_policy.cached().is_none());
            overlay.retry_after = Instant::now() + Duration::from_secs(10);
            overlay.force_keyframe();
            assert!(overlay.retry_after <= Instant::now(), "force must bypass retry backoff");
            assert!(
                !matches!(overlay.next_overlay_repeat, Deadline::Now),
                "force must not leave a permanent deadline"
            );
            assert!(
                overlay.sleep().now_or_never().is_none(),
                "force must not make the overlay immediately ready"
            );
            assert!(
                overlay.render_policy.next().is_some(),
                "forced keyframe keeps the pending overlay repaint scheduled"
            );

            // Hiding the overlay before the pending repaint is delivered must
            // not leave any deadline spinning the event loop.
            overlay.reconcile_overlay_next(false, None).await;
            assert!(overlay.overlay_current.is_none());
            assert!(
                !matches!(overlay.next_overlay_repeat, Deadline::Now),
                "hiding must not leave a permanent deadline"
            );
            assert!(
                overlay.sleep().now_or_never().is_none(),
                "hiding before delivery must not make the overlay immediately ready"
            );
        }

        fn handback_frame() -> EncodedVideoFrame {
            EncodedVideoFrame {
                pts: Instant::now().into(),
                width: 800,
                height: 480,
                data: BytesMut::from(&[0, 0, 0, 1, 0x65][..]),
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
                is_keyframe: Some(true),
                header_buf: BytesMut::new(),
                chacha_tag_buf: BytesMut::new(),
            }
        }

        struct HandbackFixture {
            overlay: OverlayManager,
            car: Arc<Mutex<VecDeque<ScreenTransmitOp>>>,
            closed: Arc<Mutex<bool>>,
        }

        fn handback_fixture(closed: bool) -> HandbackFixture {
            let car: Arc<Mutex<VecDeque<ScreenTransmitOp>>> = Default::default();
            let closed = Arc::new(Mutex::new(closed));
            let sink = ScreenTransmitProxy::new(
                Duration::ZERO,
                car.clone(),
                closed.clone(),
                Notify::new(),
                Notify::new(),
                8,
            );
            let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
            overlay.set_car_peer(TeardownGuard::new(sink, || {}));
            HandbackFixture { overlay, car, closed }
        }

        impl HandbackFixture {
            fn car_frames(&self) -> usize {
                self.car.lock().unwrap().iter().filter(|op| op.is_frame()).count()
            }
        }

        fn prepare_static_frame(overlay: &mut OverlayManager) {
            overlay.overlay_current = Some(UiState::WaitingForConnection);
            overlay
                .render_policy
                .request(overlay.render_epoch, test_view(UiState::WaitingForConnection));
            let job = overlay.render_policy.next().expect("static view scheduled");
            assert_eq!(overlay.render_policy.complete(job.ticket, true), Completion::Present);
            assert!(overlay.render_policy.delivered(job.ticket));
            overlay.overlay_last_keyframe = Some(handback_frame());
        }

        async fn deliver_static_frame(overlay: &mut OverlayManager) {
            overlay.overlay_current = Some(UiState::WaitingForConnection);
            overlay
                .render_policy
                .request(overlay.render_epoch, test_view(UiState::WaitingForConnection));
            let job = overlay.render_policy.next().expect("static view scheduled");
            overlay.overlay_render_queue.push_back(
                futures::future::ready((job.ticket, Ok(handback_frame()))).boxed(),
            );
            assert!(
                overlay.overlay_render_queue.sleep().now_or_never().is_some(),
                "ready render result must be observed"
            );
            overlay.reconcile_overlay_frame().await;
            assert!(overlay.render_policy.cached().is_some());
            assert!(overlay.overlay_last_keyframe.is_some());
            assert!(matches!(overlay.next_overlay_repeat, Deadline::SleepUntil(_)));
        }

        fn start_playing(overlay: &mut OverlayManager) {
            let clip = Arc::new(IdleClip::parse(&crate::airplay::test_clip::stream(2)).unwrap());
            let now = Instant::now();
            overlay.playback = Some(Playback {
                clip,
                next: 0,
                start: now,
                due: now,
            });
        }

        /// Simulate an elapsed repeat deadline (past the old 500 ms point)
        /// without sleeping, even if the field was already cleared.
        fn elapse_overlay_repeat(overlay: &mut OverlayManager) {
            overlay.next_overlay_repeat = Deadline::SleepUntil(Instant::now() - Duration::from_millis(1));
        }

        fn assert_overlay_not_spinning(overlay: &mut OverlayManager, case: &str) {
            assert!(!overlay.preview_playing(), "{case}: playback must stop");
            assert!(
                !matches!(overlay.next_overlay_repeat, Deadline::Now),
                "{case}: must not leave a permanent deadline"
            );
            assert!(
                !matches!(overlay.next_overlay_repeat, Deadline::SleepUntil(at) if at <= Instant::now()),
                "{case}: must not leave an elapsed repeat deadline"
            );
            assert!(
                overlay.sleep().now_or_never().is_none(),
                "{case}: overlay must not stay immediately ready"
            );
        }

        #[tokio::test]
        async fn failed_handback_never_spins_and_retries_without_stale_deadline() {
            let mut fixture = handback_fixture(true);
            prepare_static_frame(&mut fixture.overlay);
            start_playing(&mut fixture.overlay);
            fixture.overlay.retry_after = Instant::now() + Duration::from_secs(10);
            fixture.overlay.next_overlay_repeat = deadline_after(OVERLAY_REPEAT);

            fixture.overlay.stop_preview(true);
            assert!(!fixture.overlay.preview_playing());
            assert!(fixture.overlay.retry_after <= Instant::now(), "failed handback retries promptly");
            assert!(
                matches!(fixture.overlay.next_overlay_repeat, Deadline::Never),
                "failed handback must not leave a repeat deadline"
            );
            assert_overlay_not_spinning(&mut fixture.overlay, "push failed");

            // Retrying while the sink is still closed backs off; even an elapsed
            // repeat deadline must not leave sleep() immediately ready.
            fixture.overlay.reconcile_overlay_frame().await;
            assert!(fixture.overlay.retry_after > Instant::now(), "failed repeat backs off");
            assert_eq!(fixture.car_frames(), 0);
            elapse_overlay_repeat(&mut fixture.overlay);
            fixture.overlay.reconcile_overlay_frame().await;
            assert_overlay_not_spinning(&mut fixture.overlay, "push failed after repeat elapsed");

            // Reopening the sink retries via needs_keyframe/retry_after without
            // depending on the repeat deadline being due.
            *fixture.closed.lock().unwrap() = false;
            fixture.overlay.next_overlay_repeat = Deadline::Never;
            fixture.overlay.retry_after = Instant::now();
            fixture.overlay.reconcile_overlay_frame().await;
            assert_eq!(fixture.car_frames(), 1, "handback retries once the sink accepts frames");
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::SleepUntil(_)));
            assert_overlay_not_spinning(&mut fixture.overlay, "retry delivered");
        }

        #[tokio::test]
        async fn missing_cached_handback_never_spins_and_repaints_promptly() {
            let mut fixture = handback_fixture(false);
            fixture.overlay.overlay_current = Some(UiState::WaitingForConnection);
            fixture.overlay.overlay_last_keyframe = None;
            start_playing(&mut fixture.overlay);
            fixture.overlay.retry_after = Instant::now() + Duration::from_secs(10);

            fixture.overlay.stop_preview(true);
            assert!(!fixture.overlay.preview_playing());
            assert!(fixture.overlay.retry_after <= Instant::now(), "missing cache retries promptly");
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            let job = fixture
                .overlay
                .render_policy
                .next()
                .expect("missing handback frame must request a repaint");
            assert_eq!(job.view, test_view(UiState::WaitingForConnection));
            assert_overlay_not_spinning(&mut fixture.overlay, "no cached frame");

            // Keep the repaint pending past the old 500 ms repeat point.
            elapse_overlay_repeat(&mut fixture.overlay);
            fixture.overlay.reconcile_overlay_frame().await;
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            assert_overlay_not_spinning(&mut fixture.overlay, "pending repaint past repeat");

            // The pending repaint still completes and restores the repeat target.
            fixture.overlay.overlay_render_queue.push_back(
                futures::future::ready((job.ticket, Ok(handback_frame()))).boxed(),
            );
            assert!(fixture.overlay.overlay_render_queue.sleep().now_or_never().is_some());
            fixture.overlay.reconcile_overlay_frame().await;
            assert_eq!(fixture.car_frames(), 1);
            assert!(fixture.overlay.render_policy.cached().is_some());
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::SleepUntil(_)));
            assert_overlay_not_spinning(&mut fixture.overlay, "repaint delivered");
        }

        #[tokio::test]
        async fn preview_losing_screen_hidden_never_spins_after_repeat_interval() {
            let mut fixture = handback_fixture(false);
            prepare_static_frame(&mut fixture.overlay);
            start_playing(&mut fixture.overlay);

            fixture.overlay.reconcile_overlay_next(false, None).await;
            assert!(!fixture.overlay.preview_playing());
            assert!(fixture.overlay.overlay_current.is_none());
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            elapse_overlay_repeat(&mut fixture.overlay);
            fixture.overlay.reconcile_overlay_frame().await;
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            assert_overlay_not_spinning(&mut fixture.overlay, "preview lost screen");
        }

        #[tokio::test]
        async fn delivered_static_frame_then_hidden_never_spins_after_repeat_interval() {
            let mut fixture = handback_fixture(false);
            deliver_static_frame(&mut fixture.overlay).await;

            fixture.overlay.reconcile_overlay_next(false, None).await;
            assert!(fixture.overlay.overlay_current.is_none());
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            elapse_overlay_repeat(&mut fixture.overlay);
            fixture.overlay.reconcile_overlay_frame().await;
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            assert_overlay_not_spinning(&mut fixture.overlay, "delivered frame hidden");
        }

        #[tokio::test]
        async fn pending_repaint_past_repeat_interval_never_spins() {
            let mut fixture = handback_fixture(false);
            deliver_static_frame(&mut fixture.overlay).await;
            let before = fixture.car_frames();

            fixture.overlay.set_split_backend(Some(Box::new(MockBackend::compositor())));
            fixture.overlay.set_split_config(SplitConfig::parse("side", "clock"));
            assert!(fixture.overlay.render_policy.cached().is_none());
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            let job = fixture
                .overlay
                .render_policy
                .next()
                .expect("split change schedules a repaint");

            elapse_overlay_repeat(&mut fixture.overlay);
            fixture.overlay.reconcile_overlay_frame().await;
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::Never));
            assert_overlay_not_spinning(&mut fixture.overlay, "pending repaint past repeat");

            fixture.overlay.overlay_render_queue.push_back(
                futures::future::ready((job.ticket, Ok(handback_frame()))).boxed(),
            );
            assert!(fixture.overlay.overlay_render_queue.sleep().now_or_never().is_some());
            fixture.overlay.reconcile_overlay_frame().await;
            assert_eq!(fixture.car_frames(), before + 1);
            assert!(matches!(fixture.overlay.next_overlay_repeat, Deadline::SleepUntil(_)));
            assert_overlay_not_spinning(&mut fixture.overlay, "repaint delivered");
        }
    }

    #[test]
    fn native_dashboard_overlay_pairing_state_supersedes_welcome() {
        let mut overlay = OverlayManager::new(800, 480, 30, 160.0, None, "unused");
        let epoch = overlay.render_epoch;
        overlay
            .render_policy
            .request(epoch, test_view(UiState::WaitingForConnection));
        let welcome = overlay.render_policy.next().unwrap();
        let pairing = UiState::Pairing {
            device: "fixture".into(),
            pin: "123456".into(),
            car_confirms: true,
        };
        overlay
            .render_policy
            .request(epoch, test_view(pairing.clone()));
        assert_eq!(overlay.render_policy.complete(welcome.ticket, true), Completion::Discard);
        let next = overlay.render_policy.next().unwrap();
        assert_eq!(next.view, test_view(pairing));
        assert_eq!(overlay.render_policy.complete(next.ticket, true), Completion::Present);
        overlay.set_iphone_peer(None);
        assert!(!overlay.render_policy.can_present(next.ticket));
    }
}
