use catplay_bt::disconnect_peer;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    carplay_tx::{
        AirPlayTransmitter, AirPlayTransmitterProxyRef, AirPlayTransmitterSessionError, ExclusiveAudioTransport, ExclusiveScreenTransport,
        TeardownGuard,
    },
    clock::{MediaClockBox, NtpU64},
    events::CommandPending,
    modes::{ChangeModesResponse, ResourceTransferPriority},
    msg::{Command, CommandType, ControllerFeature, InfoMessageResponse, negotiate_proxied_features},
    rtsp_frame::{HttpStatus, RtspError, RtspResponse, RtspResult},
    screen::tx::ScreenTransmitProxy,
    video::Pts,
};
use catplay_tracing::ainfo;
use catplay_util::{EventToken, LazyAsync, sleep, spawn};
use catplay_util::{event_select, filling_slot, filling_slot_value, futures_xordered::FuturesOrdered, mpsc, oneshot};
use futures::{FutureExt, future::BoxFuture};
use log::{debug, error, info, warn};
// only the tests build `Display`/`HidDevice` values themselves (the production paths reach them through `InfoMessageResponse`)
#[cfg(test)]
use catplay_carplay::msg::{Display, HidDevice};
use macaddr::MacAddr6;
use std::{
    collections::VecDeque,
    path::PathBuf,
    str::FromStr,
    time::{Duration, Instant},
};

use crate::{
    airplay::{Authority, AuthorityReader, DisplayPhase, Error as MirrorError},
    airplay_adapter::H264Capabilities,
    airplay_authenticated::AuthenticatedMirrorSocket,
    airplay_bridge::AuthenticatedMirrorBridge,
    airplay_owner_port::{AudioAnchorEvidence, AudioAnchorRequest, MirrorAudioAdmission, MirrorOwnerPort, MirrorOwnerRequest, SetupFence},
    audiov2::AudioProxyUtil,
    proxy_rpc::{
        AltScreenManager, ModesArbiter, TxAdapterOp, tx_adapter::{PhoneSession, OutputLease, TxAdapterAction}, car_to_iphone_command_task::CarToIphoneCommandTask, overlay_manager::OverlayManager,
    },
};

use super::audio_negotiation::filter_audio_sample_rates_observed;

pub struct CarManager {
    status: Option<crate::status::CarStatusSession>,
    // TODO dont wrap the ref with TeardownGuard...
    car_state: TeardownGuard<AirPlayTransmitterProxyRef>,
    car_had_record: bool,
    car_media_clock: MediaClockBox,

    iphone_peer: Option<IphonePeer>,
    phone_source: Option<OutputLease>,
    pending_phone_drain: Option<oneshot::Receiver<()>>,
    pending_phone_admission: Option<(PhoneSession, AirPlayReceiverHandleRef, oneshot::Sender<RtspResult<()>>)>,
    /// Controller features enabled for the current iPhone session.
    iphone_features: Vec<ControllerFeature>,
    cmd_next: Option<CommandPending>,

    tx_closed: Option<AirPlayTransmitterSessionError>,

    overlay: OverlayManager,
    video_profile: crate::headunit_video_profile::ResolvedHeadUnitVideoProfile,
    bluetooth_adapter: String,
    alt_screen: AltScreenManager,

    modes: ModesArbiter,
    initial_screen_steal_attempted: bool,
    night_mode: bool,

    tx_current: Option<LazyAsync<RtspResult<()>>>,
    tx_queue: VecDeque<BoxFuture<'static, RtspResult<()>>>,
    pending_screen_setup: Option<oneshot::Receiver<TeardownGuard<ScreenTransmitProxy>>>,
    pending_mirror_drain: Option<oneshot::Receiver<u64>>,
    pending_mirror_source: Option<PendingMirrorSource>,
    pending_mirror_setup: Option<oneshot::Receiver<(u64, RtspResult<(ExclusiveScreenTransport, Option<ExclusiveAudioTransport>)>)>>,
    pending_mirror_cleanup: Option<oneshot::Receiver<u64>>,
    pending_audio_anchors: Option<PendingAudioAnchors>,
    mirror_cleanup_ack: Option<u64>,
    mirror_requests: Option<mpsc::Receiver<MirrorOwnerRequest>>,
    mirror_authority: Option<AuthorityReader>,

    error: Option<CarManagerError>,
    proxy_rx: mpsc::UnboundedReceiver<TxAdapterOp>,
}

struct PendingMirrorSource {
    socket: AuthenticatedMirrorSocket,
    capabilities: H264Capabilities,
    latency: Duration,
    audio: Option<MirrorAudioAdmission>,
    fence: SetupFence,
}

/// Holds both negotiated leases without installing either writer.
struct PendingAudioAnchors {
    epoch: u64,
    issued_at: Instant,
    deadline: Instant,
    screen: ExclusiveScreenTransport,
    car: ExclusiveAudioTransport,
    source: catplay_carplay::carplay_rx::sink::VerifiedAudioTransport,
    reply: oneshot::Receiver<Result<AudioAnchorEvidence, MirrorError>>,
}
impl PendingAudioAnchors {
    fn begin(
        epoch: u64,
        screen: ExclusiveScreenTransport,
        car: ExclusiveAudioTransport,
        audio: MirrorAudioAdmission,
        latency: Duration,
        now: Instant,
    ) -> Result<Self, MirrorError> {
        if !car.matches_screen(&screen.lease)
            || !audio.transport.control_trust().valid()
            || car.format() != audio.transport.format()
            || epoch == 0
            || !(Duration::from_millis(32)..=Duration::from_millis(100)).contains(&latency)
        {
            return Err(MirrorError::Permission);
        }
        let deadline = now + latency;
        let (reply, receiver) = oneshot::channel();
        audio
            .anchor_request
            .send(AudioAnchorRequest {
                epoch,
                source_stream_id: audio.transport.stream_id(),
                car_setup: car.response().clone(),
                format: car.format(),
                issued_at: now,
                deadline,
                reply,
            })
            .map_err(|_| MirrorError::Permission)?;
        Ok(Self {
            epoch,
            issued_at: now,
            deadline,
            screen,
            car,
            source: audio.transport,
            reply: receiver,
        })
    }

    fn live(&self, now: Instant) -> bool {
        // matches_screen checks BOTH live leases and the exact control handle.
        now < self.deadline && self.car.matches_screen(&self.screen.lease) && self.source.control_trust().valid()
    }

    fn validate(&self, evidence: &AudioAnchorEvidence, now: Instant) -> Result<(), MirrorError> {
        if !self.live(now)
            || evidence.epoch != self.epoch
            || evidence.source_stream_id != self.source.stream_id()
            || evidence.car_stream_id != self.car.response().stream_connection_id
            || evidence.ssrc == 0
            || evidence.observed_at < self.issued_at
            || evidence.observed_at > now
            || self
                .source
                .map_source_timestamp(evidence.source_anchor.source_timestamp)
                .is_none_or(|pts| {
                    pts.saturating_duration_since(evidence.car_anchor.pts)
                        .max(evidence.car_anchor.pts.saturating_duration_since(pts))
                        > Duration::from_nanos(1)
                })
        {
            return Err(MirrorError::Permission);
        }
        Ok(())
    }
}

impl catplay_util::EventSleeper for PendingAudioAnchors {
    async fn sleep(&mut self) -> Option<EventToken> {
        event_select!(self.reply, catplay_util::deadline(self.deadline))
    }
}

struct IphonePeer {
    car_to_iphone_proxy: FuturesOrdered<CarToIphoneCommandTask>,
    iphone: AirPlayReceiverHandleRef,
}

#[derive(Debug, Clone, thiserror::Error)]
enum CarManagerError {
    #[error("iPhone did not respond to command {0}, violating TX session sanity")]
    IphoneCommandTimeout(CommandType),
    #[error("iPhone disconnected while command proxies were inflight")]
    IphoneDisconnectedDuringProxy,

    #[error("Car failed to respond to RTSP command: {0}")]
    CarFailedToRespond(RtspError),
    #[error("Car failed screen SETUP: {0}")]
    CarFailedScreenSetup(RtspError),

    #[error("Car disconnected from RTSP session: {0}")]
    TxDisconnect(#[from] AirPlayTransmitterSessionError),
}

impl CarManager {
    pub async fn new(
        car: TeardownGuard<AirPlayTransmitterProxyRef>,
        proxy_rx: mpsc::UnboundedReceiver<TxAdapterOp>,
        persist_dir: Option<PathBuf>,
        bluetooth_adapter: String,
    ) -> RtspResult<Self> {
        Self::new_with_status(
            car,
            proxy_rx,
            persist_dir,
            bluetooth_adapter,
            None,
            crate::headunit_video_profile::HeadUnitVideoProfiles::default(),
        )
        .await
    }

    pub(crate) async fn new_with_status(
        car: TeardownGuard<AirPlayTransmitterProxyRef>,
        proxy_rx: mpsc::UnboundedReceiver<TxAdapterOp>,
        persist_dir: Option<PathBuf>,
        bluetooth_adapter: String,
        status: Option<crate::status::StatusPublisher>,
        video_profiles: crate::headunit_video_profile::HeadUnitVideoProfiles,
    ) -> RtspResult<Self> {
        let info = car.info_cached();
        let video_profile = video_profiles.resolve(info);
        let car_media_clock = car.media_clock();
        let screen = info.displays.first().ok_or(RtspError::Unknown)?;

        let (width, height, fps, dpi) = (
            screen.width_pixels,
            screen.height_pixels,
            screen.max_fps.unwrap_or(30),
            screen.dpi(),
        );
        let mut overlay = OverlayManager::new(width, height, fps, dpi, persist_dir, &bluetooth_adapter);
        if std::env::var("CATPLAY_NATIVE_DASHBOARD").as_deref() == Ok("1") && info.displays.len() == 1 {
            let dashboard = crate::ui::native_dashboard::controller::Controller::negotiate(screen, &info.hid_devices);
            if dashboard.is_some() {
                overlay.set_dashboard(dashboard);
            } else {
                warn!("Native dashboard unavailable: unsupported display or HID descriptor");
            }
        }

        let status = status.map(|publisher| {
            let session = publisher.car_connected(
                crate::status::Dimensions::observed(width, height, screen.max_fps, dpi as f64),
                car.enabled_features()
                    .contains(&ControllerFeature::AltScreen),
            );
            session.observe_headunit(info, car.enabled_features());
            session
        });
        Ok(Self {
            status,
            car_media_clock,
            car_had_record: false,
            iphone_peer: None,
            phone_source: None,
            pending_phone_drain: None,
            pending_phone_admission: None,
            iphone_features: Default::default(),
            cmd_next: None,
            overlay,
            video_profile,
            bluetooth_adapter,
            alt_screen: Default::default(),
            tx_closed: None,

            tx_queue: Default::default(),
            night_mode: *info.night_mode.clone().unwrap_or_default(),
            modes: ModesArbiter::new(&info.modes),
            initial_screen_steal_attempted: false,
            error: None,
            pending_screen_setup: Default::default(),
            pending_mirror_drain: None,
            pending_mirror_source: None,
            pending_mirror_setup: None,
            pending_mirror_cleanup: None,
            pending_audio_anchors: None,
            mirror_cleanup_ack: None,
            mirror_requests: None,
            mirror_authority: None,
            car_state: car,
            proxy_rx,
            tx_current: None,
        })
    }

    /// Install an explicitly trusted local control port before starting
    /// the worker. Default CarPlay operation has no admission port.
    pub fn attach_airplay_owner(&mut self) -> Result<MirrorOwnerPort, MirrorError> {
        if self.mirror_requests.is_some() {
            return Err(MirrorError::Permission);
        }
        let (port, requests) = MirrorOwnerPort::channel();
        self.mirror_requests = Some(requests);
        Ok(port)
    }

    fn reconcile_airplay_owner(&mut self) {
        let update = self
            .mirror_authority
            .as_ref()
            .map(|feed| feed.current(Instant::now()));
        match update {
            Some(Ok(authority)) => {
                if self.update_airplay_authority(authority).is_err() && self.overlay.mirror_phase() == DisplayPhase::RestoreRequired {
                    self.mirror_authority.take();
                }
            }
            Some(Err(_)) => {
                self.revoke_airplay();
                self.mirror_authority.take();
            }
            None => {}
        }
        let request = self.mirror_requests.as_mut().and_then(|rx| rx.take());
        match request {
            Some(MirrorOwnerRequest::Admit(admission, reply)) => {
                let admission = *admission;
                let result = admission
                    .authority
                    .current(Instant::now())
                    .and_then(|authority| {
                        let mut source = AuthenticatedMirrorSocket::from_verified_transport(
                            admission.transport,
                            admission.config,
                            authority,
                            Instant::now(),
                        )?;
                        source.bind_authority_feed(admission.authority.clone())?;
                        self.reserve_airplay(authority, source, admission.capabilities, admission.latency, admission.audio)
                    });
                if result.is_ok() {
                    self.mirror_authority = Some(admission.authority);
                }
                if reply.send(result).is_err() && result.is_ok() {
                    self.revoke_airplay();
                }
            }
            Some(MirrorOwnerRequest::Restored(epoch, reply)) => {
                let result = self.acknowledge_airplay_restored(epoch);
                if result.is_ok() {
                    self.mirror_authority.take();
                }
                let _ = reply.send(result);
            }
            Some(MirrorOwnerRequest::Revoke(reply)) => {
                self.revoke_airplay();
                self.mirror_authority.take();
                let _ = reply.send(Ok(()));
            }
            None => {}
        }
    }

    pub fn tx_idle(&self) -> bool {
        match self.tx_current.as_ref() {
            None => true,
            Some(v) if v.is_ready() => true,
            _ => false,
        }
    }

    /// Reserve the display through the same serialized transaction
    /// queue as ordinary screen setup/teardown. The authority provider
    /// is external; this is not a parking detector or an enabled endpoint.
    fn reserve_airplay(
        &mut self,
        authority: Authority,
        mut socket: AuthenticatedMirrorSocket,
        capabilities: H264Capabilities,
        latency: Duration,
        audio: Option<MirrorAudioAdmission>,
    ) -> Result<(), MirrorError> {
        if self.iphone_peer.is_some()
            || self.pending_phone_drain.is_some()
            || self.pending_phone_admission.is_some()
            || !self.car_had_record
            || !self.modes.has_screen()
            || self.pending_screen_setup.is_some()
            || self.pending_mirror_drain.is_some()
            || self.pending_mirror_setup.is_some()
            || self.pending_mirror_cleanup.is_some()
            || self.pending_mirror_source.is_some()
            || self.pending_audio_anchors.is_some()
            || !socket.has_verified_control()
            || socket.epoch() != authority.epoch
            || socket.terminal().is_some()
            || !self.tx_idle()
            || !self.tx_queue.is_empty()
        {
            return Err(MirrorError::Permission);
        }
        if let Some(audio) = audio.as_ref() {
            if !(Duration::from_millis(32)..=Duration::from_millis(100)).contains(&latency)
                || audio.anchor_request.is_canceled()
                || !socket
                    .control_trust()
                    .is_some_and(|t| t.same_session(audio.transport.control_trust()))
            {
                return Err(MirrorError::Permission);
            }
        }
        socket.update_authority(authority, Instant::now())?;
        let normal = self.overlay.reserve_mirror(authority)?;
        self.mirror_cleanup_ack = None;
        self.pending_mirror_source = Some(PendingMirrorSource {
            socket,
            capabilities,
            latency,
            audio,
            fence: SetupFence::new(),
        });
        let tx = self.car_state.clone();
        let (done, completion) = oneshot::channel();
        let epoch = authority.epoch;
        self.pending_mirror_drain = Some(completion);
        self.tx_queue.push_back(
            async move {
                drop(normal);
                tx.drain_teardown_queue().await?;
                done.send(epoch).map_err(|_| RtspError::Closed)
            }
            .boxed(),
        );
        Ok(())
    }

    pub fn update_airplay_authority(&mut self, authority: Authority) -> Result<(), MirrorError> {
        if !self.modes.has_screen() {
            self.revoke_airplay();
            return Err(MirrorError::Permission);
        }
        if let Err(error) = self.overlay.update_mirror_authority(authority) {
            if self.overlay.mirror_phase() == DisplayPhase::RestoreRequired {
                self.revoke_airplay();
            }
            return Err(error);
        }
        if let Some(source) = self.pending_mirror_source.as_mut() {
            if let Err(e) = source.socket.update_authority(authority, Instant::now()) {
                self.revoke_airplay();
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn revoke_airplay(&mut self) {
        self.pending_audio_anchors.take();
        self.pending_mirror_source.take();
        self.overlay.revoke_mirror();
    }

    /// Only after exclusive TEARDOWN acknowledgment AND independent
    /// confirmation of safe display restoration or complete session reset.
    pub fn acknowledge_airplay_restored(&mut self, epoch: u64) -> Result<(), MirrorError> {
        if self.mirror_cleanup_ack != Some(epoch)
            || self.pending_mirror_drain.is_some()
            || self.pending_mirror_setup.is_some()
            || self.pending_mirror_cleanup.is_some()
            || self.pending_audio_anchors.is_some()
            || self.pending_screen_setup.is_some()
        {
            return Err(MirrorError::Permission);
        }
        self.overlay.acknowledge_mirror_restored(epoch)?;
        self.mirror_cleanup_ack = None;
        Ok(())
    }

    fn accept_mirror_setup(
        &mut self,
        epoch: u64,
        screen: ExclusiveScreenTransport,
        car_audio: Option<ExclusiveAudioTransport>,
    ) -> Result<(), MirrorError> {
        let source = self
            .pending_mirror_source
            .as_mut()
            .ok_or(MirrorError::Epoch)?;
        match (source.audio.take(), car_audio) {
            (Some(audio), Some(car)) => {
                self.pending_audio_anchors = Some(PendingAudioAnchors::begin(
                    epoch,
                    screen,
                    car,
                    audio,
                    source.latency,
                    Instant::now(),
                )?);
                Ok(())
            }
            (None, None) => {
                let source = self
                    .pending_mirror_source
                    .take()
                    .ok_or(MirrorError::Epoch)?;
                let bridge = AuthenticatedMirrorBridge::from_transport(source.socket, screen, source.capabilities, source.latency)?;
                self.overlay.install_mirror(bridge)
            }
            _ => Err(MirrorError::Permission),
        }
    }

    fn reconcile_audio_anchors(&mut self) {
        let now = Instant::now();
        let Some(pending) = self.pending_audio_anchors.as_mut() else {
            return;
        };
        if self.overlay.mirror_phase() != DisplayPhase::AwaitingMirror
            || self.overlay.mirror_epoch() != pending.epoch
            || !self.modes.has_screen()
            || self.iphone_peer.is_some()
            || !pending.live(now)
        {
            self.revoke_airplay();
            return;
        }
        let Some(response) = pending.reply.take() else {
            return;
        };
        let pending = self.pending_audio_anchors.take().unwrap();
        let result = (|| {
            let evidence = response.map_err(|_| MirrorError::Permission)??;
            pending.validate(&evidence, now)?;
            let source = self
                .pending_mirror_source
                .take()
                .ok_or(MirrorError::Epoch)?;
            let authority = source
                .socket
                .authority_feed()
                .ok_or(MirrorError::Permission)?
                .clone();
            // current() already denies revoked, stale, unknown or ineligible authority.
            if authority.current(now)?.epoch != pending.epoch {
                return Err(MirrorError::Epoch);
            }
            let mut bridge = AuthenticatedMirrorBridge::from_transport(source.socket, pending.screen, source.capabilities, source.latency)?;
            let output = crate::airplay_audio_output::NativeAudioOutput::from_transport(
                pending.car,
                evidence.car_anchor,
                authority,
                now,
                source.latency,
            )?;
            let companion = crate::airplay_audio_bridge::NativeAudioBridge::from_verified_transport(
                pending.source,
                output,
                evidence.source_anchor,
                evidence.ssrc,
                now,
                source.latency,
            )?;
            bridge.attach_audio(companion)?;
            if Instant::now() >= pending.deadline {
                return Err(MirrorError::Permission);
            }
            self.overlay.install_mirror(bridge)
        })();
        if result.is_err() {
            self.revoke_airplay();
        }
    }

    fn reconcile_airplay_transaction(&mut self) {
        // Do not adopt even a successful transport if the pending
        // input has expired during the negotiation.
        if self.pending_mirror_source.as_mut().is_some_and(|s| {
            s.socket.tick(Instant::now()).is_err()
                || s.socket.terminal().is_some()
                || s.audio
                    .as_ref()
                    .is_some_and(|a| a.anchor_request.is_canceled())
        }) {
            self.revoke_airplay();
        }
        let phase = self.overlay.mirror_phase();
        if phase == DisplayPhase::RestoreRequired {
            // Cancel queued transmitter work before observing late
            // completions, including revocation by the overlay itself.
            self.pending_audio_anchors.take();
            self.pending_mirror_source.take();
        }
        let epoch = self.overlay.mirror_epoch();
        // A delayed SETUP completion can never activate a revoked epoch.
        // Keep the completion receiver until the transaction ends, so
        // dropping the transport precedes cleanup.
        if let Some(completion) = self.pending_mirror_setup.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_mirror_setup.take();
            match result {
                Ok((completed, Ok((transport, car_audio))))
                    if completed == epoch
                        && phase == DisplayPhase::AwaitingMirror
                        && self.modes.has_screen()
                        && self.iphone_peer.is_none() =>
                {
                    if self
                        .accept_mirror_setup(epoch, transport, car_audio)
                        .is_err()
                    {
                        self.revoke_airplay();
                    }
                }
                _ => self.revoke_airplay(),
            }
        }

        self.reconcile_audio_anchors();

        if let Some(completion) = self.pending_mirror_cleanup.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_mirror_cleanup.take();
            if matches!(result,Ok(done) if done==epoch && self.overlay.mirror_phase()==DisplayPhase::RestoreRequired) {
                self.mirror_cleanup_ack = Some(epoch);
            } else {
                self.revoke_airplay();
            }
        }

        match self.overlay.mirror_phase() {
            DisplayPhase::AwaitingMirror
                if self.pending_mirror_setup.is_none() && self.pending_mirror_drain.is_none() && self.pending_audio_anchors.is_none() =>
            {
                let Some(source) = self.pending_mirror_source.as_ref() else {
                    self.revoke_airplay();
                    return;
                };
                if !self.modes.has_screen() || self.iphone_peer.is_some() {
                    self.revoke_airplay();
                    return;
                }
                let latency = source.latency;
                let audio = source.audio.as_ref().map(|a| a.transport.format());
                let Some((authority, control)) = source
                    .socket
                    .authority_feed()
                    .zip(source.socket.control_trust())
                else {
                    self.revoke_airplay();
                    return;
                };
                let allow = source
                    .fence
                    .predicate(authority.clone(), control.clone(), epoch);
                let tx = self.car_state.clone();
                let (done, completion) = oneshot::channel();
                self.pending_mirror_setup = Some(completion);
                self.tx_queue.push_back(
                    async move {
                        // Transfer result (including failure) to the owner.
                        // The transmitter keeps uncertain SETUP reserved.
                        let result = tx.setup_exclusive_av(latency, audio, allow).await;
                        done.send((epoch, result)).map_err(|_| RtspError::Closed)
                    }
                    .boxed(),
                );
            }
            DisplayPhase::RestoreRequired => {
                self.pending_audio_anchors.take();
                self.pending_mirror_source.take();
                if self.pending_mirror_drain.is_none()
                    && self.pending_mirror_setup.is_none()
                    && self.pending_mirror_cleanup.is_none()
                    && self.mirror_cleanup_ack != Some(epoch)
                {
                    let tx = self.car_state.clone();
                    let (done, completion) = oneshot::channel();
                    self.pending_mirror_cleanup = Some(completion);
                    self.tx_queue.push_back(
                        async move {
                            tx.drain_teardown_queue().await?;
                            done.send(epoch).map_err(|_| RtspError::Closed)
                        }
                        .boxed(),
                    );
                }
            }
            _ => {}
        }
    }

    pub fn recover_inflight(cmd: &mut CommandPending) {
        match cmd.command().get_type() {
            CommandType::ForceKeyFrame
            | CommandType::RequestSiri
            | CommandType::RequestUI
            | CommandType::SetNightMode
            | CommandType::SetLimitedUI
            | CommandType::HidSendReport => {
                warn!("Recovering inflight {} by returning 200 OK", cmd.command().get_type());
                cmd.respond_ok();
            }
            CommandType::ChangeModes => {
                warn!("Recovering inflight ChangeModes by returning an error to the car");
                let _ = cmd.respond_plist(HttpStatus::Ok, ChangeModesResponse::error(2));
            }
            _ => {}
        }
    }

    pub fn background(self) {
        tokio::spawn(async move { self.worker().await });
    }

    pub async fn worker(mut self) {
        debug!("worker start");

        loop {
            if let Err(err) = self.reconcile().await {
                if let Some(status) = self.status.as_ref() {
                    status.failed();
                }
                error!("Exiting CarManager because of err: {err}");
                return;
            }

            self.sleep().await.unwrap();
        }
    }

    async fn sleep(&mut self) -> Option<EventToken> {
        let tx = self.car_state.clone();

        if self.tx_idle()
            && let Some(task) = self.tx_queue.pop_front()
        {
            self.tx_current.replace(LazyAsync::new(move || task));
        }

        event_select!(
            self.overlay,
            self.alt_screen,
            self.proxy_rx,
            self.pending_screen_setup,
            self.pending_mirror_drain,
            self.pending_phone_drain,
            self.pending_mirror_setup,
            self.pending_audio_anchors,
            self.pending_mirror_cleanup,
            self.mirror_requests,
            filling_slot(&mut self.cmd_next, tx.pop_command()),
            filling_slot_value(&mut self.tx_closed, tx.closed()),
            self.iphone_peer
                .as_mut()
                .map(|p| &mut p.car_to_iphone_proxy),
            self.tx_current
        )
    }

    async fn reconcile(&mut self) -> Result<(), CarManagerError> {
        if !self.car_had_record {
            self.car_had_record = true;
            let tx = self.car_state.clone();
            self.tx_queue.push_back(
                async move {
                    let ret = tx.record().boxed().await;
                    catplay_util::sleep(Duration::from_millis(50)).await;

                    ret
                }
                .boxed(),
            );
        }

        if let Some(err) = self.tx_closed.clone() {
            return Err(err)?;
        }

        if let Some(err) = self.error.clone() {
            return Err(err)?;
        }

        if let Some(tx_current) = self.tx_current.as_mut()
            && let Some(Err(err)) = tx_current.as_ref()
        {
            return Err(CarManagerError::CarFailedToRespond(err.clone()));
        }

        if let Some(err) = self.tx_closed.take() {
            return Err(CarManagerError::TxDisconnect(err));
        }

        if let Some(completion) = self.pending_phone_drain.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_phone_drain.take();
            // A dropped completion is not evidence of downstream teardown.
            result.map_err(|_| CarManagerError::CarFailedToRespond(RtspError::Closed))?;
            if let Some((source, handle, admitted)) = self.pending_phone_admission.take() {
                self.admit_phone(source, handle, admitted);
            }
        }

        if let Some(completion) = self.pending_mirror_drain.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_mirror_drain.take();
            match result {
                Ok(epoch) => {
                    if self.overlay.acknowledge_normal_drained(epoch).is_err() {
                        self.overlay.revoke_mirror();
                    }
                }
                Err(_) => self.overlay.revoke_mirror(),
            }
        }

        if let Some(os) = self.pending_screen_setup.as_mut()
            && let Some(Ok(screen)) = os.take()
        {
            self.pending_screen_setup.take();
            self.overlay.set_car_peer(screen);
        }

        if let Some(peer) = self.iphone_peer.as_mut()
            && let Some(mut completed) = peer.car_to_iphone_proxy.take()
        {
            if !completed.cmd.is_complete() {
                warn!(
                    "Recovering car command {:?} after iPhone proxy ended without response",
                    completed.command
                );
                Self::recover_inflight(&mut completed.cmd);

                // TODO: if recover_inflight did nothing, throw sanity error here
            } else if let Command::ChangeModes(ref _v) = completed.command
                && let Some(resp) = completed.response
                && let Ok(p) = resp.get_plist()
            {
                // TODO: if command completed without response, there probably should be a seperate path
                // that clears FIFO state
                warn!("FIFO on_peer_change_modes_end {p:?}");
                self.modes.on_peer_change_modes_end(&p);
            }
        }

        if let Some(op) = self.proxy_rx.take() {
            self.dispatch_tx_op(op);
        }

        if let Some(cmd) = self.cmd_next.take() {
            self.dispatch_car_command(cmd).await;
        }

        self.flush_modes();

        // Don't attempt to forcefully steal Screen if we have a peer and arbitration is active as that will be glitchy
        if self.iphone_peer.is_none() && !self.initial_screen_steal_attempted {
            self.initial_screen_steal_attempted = true;
            self.modes
                .try_steal_screen(ResourceTransferPriority::NiceToHave);
        }
        self.flush_modes();

        self.reconcile_airplay_owner();
        let phone = self.iphone_peer.is_some();
        let phone_state = self
            .status
            .as_ref()
            .map(|status| crate::ui::native_dashboard::presentation::PhoneState::from_link(status.phone_link(phone)));
        self.overlay
            .reconcile(self.modes.has_screen(), phone_state)
            .await;
        self.reconcile_airplay_transaction();

        if let Some(screen) = self.alt_screen.reconcile().await {
            self.schedule_alt_screen_teardown(screen);
        }

        self.publish_status();
        Ok(())
    }

    fn publish_status(&mut self) {
        if let Some(status) = self.status.as_ref() {
            use crate::status::DisplayState;
            let main = if self.overlay.has_car_peer() {
                DisplayState::Active
            } else if self.pending_screen_setup.is_some() {
                DisplayState::Negotiated
            } else {
                DisplayState::Inactive
            };
            status.observe(self.iphone_peer.is_some(), main, self.alt_screen.status_state());
        }
    }

    pub fn flush_modes(&mut self) {
        // This enforces very important ordering
        // iPhone takes screen: modesChanged, SETUP
        // Accessory takes screen: modesChanged, TEARDOWN

        if self.modes.modes_dirty() {
            self.modes.clear_dirty();

            let modes = self.modes.modes_mut().serialize_to_state();
            info!("Modes dirty, scheduling modesChanged {modes:?}");

            let tx = self.car_state.clone();
            self.tx_queue
                .push_back(async move { tx.assert_modes(modes).await }.boxed());
        }

        if !self.modes.has_screen() || self.iphone_peer.is_some() {
            self.revoke_airplay();
        }
        if self.modes.has_screen()
            && self.overlay.normal_screen_allowed()
            && !self.overlay.has_car_peer()
            && self.pending_screen_setup.is_none()
        {
            info!("Scheduling screen SETUP");
            // Ensure screen is SETUP
            let tx = self.car_state.clone();

            let (otx, orx) = oneshot::channel();
            self.pending_screen_setup.replace(orx);
            let modes = self.modes.modes_mut().serialize_to_state();

            self.tx_queue.push_back(
                async move {
                    tx.assert_modes(modes).await?;

                    warn!("Screen SETUP start");
                    let screen = tx.setup_screen(Duration::from_millis(25)).await?;
                    warn!("Screen SETUP end");
                    otx.send(screen).map_err(|_| RtspError::Closed)
                }
                .boxed(),
            );
        } else if !self.modes.has_screen() && self.overlay.has_car_peer() && self.pending_screen_setup.is_none() {
            // Ensure screen is TEARDOWN
            info!("Scheduling screen TEARDOWN");

            let screen = self.overlay.drop_car_peer();
            let tx = self.car_state.clone();
            let modes = self.modes.modes_mut().serialize_to_state();

            self.tx_queue.push_back(
                async move {
                    drop(screen);
                    tx.drain_teardown_queue().await?;
                    tx.assert_modes(modes).await?;
                    Ok(())
                }
                .boxed(),
            );
        }
    }

    fn schedule_alt_screen_setup(&mut self, source: OutputLease, uuid: Option<String>) {
        info!("Scheduling alt screen SETUP for display {uuid:?}");

        let tx = self.car_state.clone();
        let (otx, orx) = oneshot::channel();
        self.alt_screen.set_pending_setup(orx);

        self.tx_queue.push_back(
            async move {
                // A SETUP queued behind a phone disconnect must not reach the
                // car on behalf of the retired phone.
                if source.retired() { return Ok(()); }
                warn!("Alt screen SETUP start");
                match tx.setup_alt_screen(Duration::from_millis(25), uuid).await {
                    Ok(screen) => {
                        warn!("Alt screen SETUP end");
                        let _ = otx.send(screen);
                    }
                    // Not critical to session's sanity, the main screen continues to work without the alt screen
                    Err(err) => error!("Car failed alt screen SETUP: {err}"),
                }
                Ok(())
            }
            .boxed(),
        );
    }

    fn schedule_alt_screen_teardown(&mut self, screen: TeardownGuard<ScreenTransmitProxy>) {
        info!("Scheduling alt screen TEARDOWN");

        let tx = self.car_state.clone();
        self.tx_queue.push_back(
            async move {
                drop(screen);
                tx.drain_teardown_queue().await
            }
            .boxed(),
        );
    }

    fn sanity_error(&mut self, error: CarManagerError) {
        if self.error.is_none() {
            self.error.replace(error);
        }
    }

    pub fn dispatch_tx_op(&mut self, op: TxAdapterOp) {
        let TxAdapterOp { source, action } = op;
        let owns_output = self.phone_source.as_ref().is_some_and(|owner| owner.same(&source));
        match action {
            TxAdapterAction::IphoneConnected { handle, admitted } => {
                // Do not implicitly switch the physical head unit. The
                // receiver awaits this decision after acquiring its lock.
                if source.retired() || self.iphone_peer.is_some() {
                    if !owns_output { source.retire(); }
                    let result = if owns_output && !source.retired() {
                        Ok(())
                    } else {
                        Err(RtspError::UnexpectedState("relay output already owned or session retired".into()))
                    };
                    let _ = admitted.send(result);
                    return;
                }
                if self.pending_phone_drain.is_some() {
                    if self.pending_phone_admission.is_some() {
                        source.retire();
                        let _ = admitted.send(Err(RtspError::UnexpectedState("phone admission already pending".into())));
                    } else {
                        self.pending_phone_admission = Some((source, handle, admitted));
                    }
                } else {
                    self.admit_phone(source, handle, admitted);
                }
                return;
            }
            TxAdapterAction::IphoneDisconnected => {
                if owns_output {
                    self.on_peer_disconnect();
                } else if self.pending_phone_admission.as_ref().is_some_and(|(pending, _, _)| pending.same(&source)) {
                    source.retire();
                    self.pending_phone_admission.take();
                }
                return;
            }
            // /info is allowed before initial SETUP for the legacy path.
            // It is read-only with respect to CarManager phone ownership.
            TxAdapterAction::PatchInfo { mut info, patched } if !source.retired() && (owns_output || self.iphone_peer.is_none()) => {
                self.on_patch_info(&mut info);
                let _ = patched.send(info);
                return;
            }
            _ if !owns_output || source.retired() => return,
            action => {
                let lease = self.phone_source.as_ref().unwrap().clone();
                if !lease.retired() { self.dispatch_owned_tx_action(lease, action); }
            }
        }
    }

    fn admit_phone(
        &mut self,
        source: PhoneSession,
        handle: AirPlayReceiverHandleRef,
        admitted: oneshot::Sender<RtspResult<()>>,
    ) {
        let lease = match source.claim_output() {
            Ok(lease) => lease,
            Err(error) => {
                let _ = admitted.send(Err(error));
                source.retire();
                return;
            }
        };
        if admitted.send(Ok(())).is_err() || lease.retired() {
            lease.retire();
            return;
        }
        self.phone_source = Some(lease);
        self.on_peer_connected(handle);
    }

    fn dispatch_owned_tx_action(&mut self, source: OutputLease, action: TxAdapterAction) {
        match action {
            TxAdapterAction::IphoneConnected { .. } | TxAdapterAction::IphoneDisconnected | TxAdapterAction::PatchInfo { .. } => {}
            TxAdapterAction::ScreenChannel { channel } => {
                debug!("iPhone: screen");
                self.overlay.set_iphone_peer_screen(Some(channel));
            }
            TxAdapterAction::AltScreenChannel { channel, uuid } => {
                debug!("iPhone: alt screen");
                if let Some(screen) = self.alt_screen.set_iphone_screen(channel, uuid.clone()) {
                    self.schedule_alt_screen_teardown(screen);
                }
                self.schedule_alt_screen_setup(source, uuid);
            }
            TxAdapterAction::NegotiateFeatures { offered, enabled } => {
                let _ = enabled.send(self.on_negotiate_features(&offered));
            }
            TxAdapterAction::Modes { modes, .. } => {
                warn!("Peer modes updated: {modes:?}");
                self.modes.on_peer_modes_changed(&modes.serialize());
            }
            TxAdapterAction::Command { command, response } => {
                self.on_iphone_command_owned(&command, response, source);
            }
            TxAdapterAction::SetupAudio {
                latency,
                stream_type,
                audio_type,
                audio_format,
                pcm_format,
                duplex,
                response,
            } => {
                let tx = self.car_state.clone();
                // This notification is only for actual RTP audio SETUP.
                // Older detached callbacks are fenced to this car and stream.
                let audio_observer = self.status.as_ref().and_then(|status| status.begin_audio());
                self.tx_queue.push_back(
                    async move {
                        if source.retired() { return Ok(()); }
                        let result = AudioProxyUtil::open_audio(
                            tx, latency, stream_type, audio_type, audio_format,
                            pcm_format, duplex, audio_observer, &source,
                        ).await;
                        // A late completion must not hand a recorder to a retired phone.
                        if !source.retired() { let _ = response.send(result); }
                        Ok(())
                    }
                    .boxed(),
                );
            }
        }
    }

    pub fn on_peer_connected(&mut self, handle: AirPlayReceiverHandleRef) {
        self.revoke_airplay();
        debug!("iPhone: peer");

        self.iphone_peer.replace(IphonePeer {
            car_to_iphone_proxy: Default::default(),
            iphone: handle.clone(),
        });
        self.iphone_features.clear();
        if let Some(status) = self.status.as_ref() {
            status.clear_phone_negotiation();
        }
        self.overlay.set_iphone_peer(Some(handle.clone()));
        self.publish_status();
    }

    pub fn on_negotiate_features(&mut self, offered: &[ControllerFeature]) -> Vec<ControllerFeature> {
        let car_features = self.car_state.enabled_features();
        let mut enabled = negotiate_proxied_features(offered, car_features);
        self.video_profile.restrict_features(&mut enabled);
        // Phase 1 (#629): do not echo the viewAreas feature bit unless the dual gate is enabled.
        // Default off: nothing is advertised unless explicitly opted in.
        if !catplay_carplay::msg::view_area_declaration_enabled(false) {
            enabled.retain(|f| *f != ControllerFeature::ViewAreas);
        }

        info!("Controller features enabled by the car: {car_features:?}, offered by iPhone: {offered:?}, enabled: {enabled:?}");
        self.iphone_features = enabled.clone();
        if let Some(status) = self.status.as_ref() {
            status.alternate_supported(enabled.contains(&ControllerFeature::AltScreen));
            status.phone_negotiated(&enabled);
        }
        enabled
    }

    pub fn on_peer_disconnect(&mut self) {
        let had_source = self.phone_source.take().map(|source| source.retire()).is_some();
        if let Some(status) = self.status.as_ref() {
            status.phone_disconnected();
        }
        debug!("iPhone gone?");
        if let Some(peer) = self.iphone_peer.take() {
            // If iPhone happened to disconnect while we were proxying commands
            // treat this as a hard sanity error
            if !peer.car_to_iphone_proxy.is_empty() {
                // TODO: this should use recover_inflight
                // but for now there's no API to deconstruct FuturesOrdered into parts to access the tasks
                self.sanity_error(CarManagerError::IphoneDisconnectedDuringProxy);
            }
            warn!("modes.on_peer_disconnect()");
            self.modes.on_peer_disconnect();
        }
        self.iphone_features.clear();
        self.overlay.set_iphone_peer_screen(None);
        self.overlay.set_iphone_peer(None);

        if let Some(screen) = self.alt_screen.reset() {
            self.schedule_alt_screen_teardown(screen);
        }
        if had_source {
            // Serialize behind all old SETUP/command tasks. The main screen
            // stays connected for the overlay; its source/keyframe gate is
            // independently reset by the existing overlay manager.
            let tx = self.car_state.clone();
            let (done, completion) = oneshot::channel();
            self.pending_phone_drain = Some(completion);
            self.tx_queue.push_back(async move {
                tx.drain_teardown_queue().await?;
                done.send(()).map_err(|_| RtspError::Closed)
            }.boxed());
        }
        self.publish_status();
    }

    pub fn on_patch_info(&mut self, info: &mut InfoMessageResponse) {
        let car = self.car_state.clone();

        let info_patched = {
            let mut other = car.info_cached().clone();
            info!("CarPlay info of the car: {other:?}");

            // Sync data based on car probe
            // Time-sensitive fields: modes, night_mode (best-effort initial sync)
            // Use cached info; protocol says /info could be called more than once, but that never happens in practice.
            let _ = filter_audio_sample_rates_observed(&mut info.audio_formats, &other.audio_formats, &other.audio_latencies);
            let info_clone = info.clone();

            if !self.iphone_features.contains(&ControllerFeature::AltScreen) {
                // Without altScreen only the main display can be driven. Advertising additional displays (e.g. an instrument cluster)
                // anyway makes the iPhone tear down the session right after RECORD.
                restrict_to_main_display(&mut other);
            }

            let mut merged = InfoMessageResponse {
                hid_devices: other.hid_devices,
                hid_languages: other.hid_languages,
                right_hand_drive: other.right_hand_drive,

                night_mode: Some(self.night_mode.into()),
                modes: self.modes.modes_mut().serialize_to_info_request(),

                oem_icon: other.oem_icon,
                oem_icon_label: Some("CatPlay".into()),
                oem_icon_visible: other.oem_icon_visible,
                oem_icons: other.oem_icons,

                manufacturer: other.manufacturer,
                model: other.model,
                displays: other.displays,

                audio_latencies: other.audio_latencies,
                features: other.features,

                ..info_clone
            };
            // Phase 1 (#629): do not advertise view-area declaration unless the dual gate is enabled.
            if !catplay_carplay::msg::view_area_declaration_enabled(false) {
                for display in &mut merged.displays {
                    display.clear_view_area_declaration();
                }
            }
            merged
        };
        *info = info_patched;
        info!("CarPlay info returned to iPhone (merged): {info:?}");
    }

    fn on_iphone_command_owned(&mut self, command: &Command, response: oneshot::Sender<RtspResponse>, source: OutputLease) {
        // Received over Wi-Fi; blocks RX RTSP thread

        const TIMEOUT: Duration = Duration::from_secs(10);
        let command = command.clone();
        let car = self.car_state.clone();

        let proxy = match command.get_type() {
            CommandType::DuckAudio | CommandType::UnduckAudio | CommandType::HidSetInputMode | CommandType::RequestUI => true,
            CommandType::DisableBluetooth => {
                let command = command.clone();
                let adapter = self.bluetooth_adapter.clone();
                let source = source.clone();
                let task = spawn(async move {
                    if source.retired() { return; }
                    let Command::DisableBluetooth(cmd) = command else {
                        return;
                    };

                    if let Some((adapter, id)) = bluetooth_disconnect_target(&adapter, &cmd.device_id) {
                        warn!("Disconnecting BT peer {id} on {adapter}");
                        let _ = disconnect_peer(&adapter, id).await;
                    }
                });
                task.detach();
                true
            }
            _ => false,
        };

        if proxy {
            info!("Proxying iPhone command {command:?}");

            self.tx_queue.push_back(
                async move {
                    if source.retired() { return Ok(()); }
                    // Send command over USB; blocks with 10s timeout
                    let start = Instant::now();

                    let outcome = match car.send_command_noresp(&command, TIMEOUT) {
                        Ok(pending) => pending.await,
                        Err(err) => Err(err),
                    };
                    match outcome {
                        Ok(resp) => {
                            info!("Car responded after {:?} with {resp:?}", Instant::now() - start);
                            if !source.retired() { let _ = response.send(resp); }
                            Ok(())
                        }
                        // A failure for a phone that was retired while in flight is
                        // not a car fault. It must not fail the selected phone's session.
                        Err(err) if source.retired() => {
                            warn!("Retired iPhone command failed after disconnect: {err}");
                            Ok(())
                        }
                        Err(err) => {
                            // Error is Closed/Timeout: critical to session's sanity
                            error!("Car did not respond to command {command:?}: {err}");
                            let _ = response.send(RtspResponse::new(None, HttpStatus::InternalServerError));
                            Err(err)
                        }
                    }
                }
                .boxed(),
            );
        } else {
            if command.get_type() != CommandType::ModesChanged {
                warn!("Ignored iPhone command type {}", command.get_type());
            }

            let _ = response.send(RtspResponse::new(None, HttpStatus::Ok));
        }
    }

    async fn dispatch_car_command(&mut self, mut cmd: CommandPending) {
        // A command directed at the mirror must not activate an unseen
        // normal menu, pairing dialog, or phone view during restoration.
        if !self.overlay.normal_screen_allowed() && matches!(cmd.command(), Command::HidSendReport(_) | Command::ForceKeyFrame(_)) {
            self.revoke_airplay();
            cmd.respond_ok();
            return;
        }
        // Received over USB; this function can run in background outside of RTSP TX thread
        // [starts synchronously, but the async task will run in background]
        // This is also latency-sensitive (like hid events) so it makes sense to have a few inflight commands at a time
        // in this direction (and that's implemented already)

        match self.iphone_peer.as_mut() {
            Some(_) => self.on_car_command_connected(cmd),
            None => self.on_car_command_unconnected(cmd).await,
        }
    }

    fn on_car_command_connected(&mut self, mut cmd: CommandPending) {
        let peer = self.iphone_peer.as_mut().expect("iPhone peer missing");
        let phone = peer.iphone.clone();
        let cmd_type = cmd.command().get_type();

        if let Command::HidSendReport(hid) = cmd.command_mut() {
            let car_media_clock = &mut self.car_media_clock;

            let decoded = hid
                .timestamp
                .map(|t| car_media_clock.decode_local(NtpU64(t)));
            if let Some(decoded) = decoded {
                debug!("HID event delta: {}", Pts(decoded));
            }
            let encoded = decoded.and_then(|t| phone.media_clock().encode_remote(t).map(|t| t.0));
            hid.timestamp = encoded;
        }

        if let Command::SetNightMode(mode) = cmd.command() {
            self.night_mode = mode.night_mode;
        }

        if let Command::ChangeModes(cm) = cmd.command() {
            self.modes.on_peer_change_modes_start(cm);
        }

        #[derive(PartialEq, Eq)]
        enum ProxyType {
            None,
            Proxy,
            ProxyFastAck,
        }

        pub fn proxy_type(cmd: &Command) -> ProxyType {
            match cmd.get_type() {
                CommandType::ChangeModes
                | CommandType::ForceKeyFrame // TODO
                | CommandType::RequestSiri
                | CommandType::RequestUI
                | CommandType::SetNightMode
                | CommandType::SetLimitedUI
                | CommandType::ChangeMapZoomLevel => ProxyType::Proxy,
                // Some cars won't queue more than one HID command at a time, and waiting for iPhone's response
                // generates too much latency.
                CommandType::HidSendReport => ProxyType::ProxyFastAck,
                _ => ProxyType::None,
            }
        }

        let proxy = proxy_type(cmd.command());

        match proxy {
            ProxyType::None => {
                info!("Ignored car command type {cmd_type}");
                cmd.respond_ok();
            }
            ProxyType::Proxy | ProxyType::ProxyFastAck => {
                let fast_ack = proxy == ProxyType::ProxyFastAck;
                if fast_ack {
                    cmd.respond_ok();
                }

                let command = cmd.command().clone();
                let command0 = cmd.command().clone();
                ainfo!("Proxying car command {:?}", command0.clone());

                let task = CarToIphoneCommandTask::new(phone, cmd, command);
                peer.car_to_iphone_proxy.push_back(task);
            }
        }
    }

    async fn on_car_command_unconnected(&mut self, mut cmd: CommandPending) {
        match cmd.command() {
            Command::ChangeModes(v) => {
                // With no iPhone peer connected, we accept all requested mode changes (and adjust SETUP/TEARDOWN of screen soon after)
                // unless the request makes no sense, then we reject it.
                // Don't treat such rejection as a hard sanity error; let the car decide what it wants to do.
                info!("Attempting to accept car's ChangeModes as-is: {v:?}");
                let resp = self.modes.process_car_request(v);

                if resp.is_error() {
                    warn!("Rejecting car's ChangeModes: {v:?}");
                }

                sleep(Duration::from_millis(10)).await;

                if let Err(_err) = cmd.respond_plist(HttpStatus::Ok, resp) {
                    cmd.respond_err();
                }

                // Will immediately send modesChanged (because dirty flag is active)
            }
            Command::ForceKeyFrame(_) => {
                if self.modes.has_screen() {
                    self.overlay.force_keyframe();
                }
                cmd.respond_ok();
            }
            Command::HidSendReport(hid) => {
                let timestamp = if self.overlay.dashboard_enabled() {
                    let now = self.car_media_clock.encode_local(Instant::now()).0;
                    hid.timestamp
                        .filter(|t| now.wrapping_sub(*t) <= (2u64 << 32))
                        .map(|t| self.car_media_clock.decode_local(NtpU64(t)))
                } else {
                    None
                };
                if !self
                    .overlay
                    .on_dashboard_hid(&hid.uuid, hid.hid_report.as_ref(), timestamp, self.modes.has_screen())
                {
                    self.overlay.on_hid_interact();
                }
                cmd.respond_ok();
            }
            Command::SetNightMode(v) => {
                self.night_mode = v.night_mode;
                cmd.respond_ok();
            }
            Command::RequestUI(_) => {
                warn!("requestUI during overlay!");
                self.modes.request_ui();
                self.modes.mark_dirty();

                sleep(Duration::from_millis(100)).await;
                cmd.respond_ok();
            }
            _ => cmd.respond_ok(),
        };
    }
}

/// Keeps only the main display while preserving the car's complete HID list.
fn restrict_to_main_display(info: &mut InfoMessageResponse) {
    info.displays.truncate(1);
}

impl Drop for CarManager {
    fn drop(&mut self) {
        if let Some((source, _, _)) = self.pending_phone_admission.take() { source.retire(); }
        if let Some(source) = self.phone_source.take() { source.retire(); }
        self.revoke_airplay();
        // TODO ensure closed in all cases
        if let Some(phone) = self.iphone_peer.take() {
            phone
                .iphone
                .close(RtspError::UnexpectedState("TX proxy is closing".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN_UUID: &str = "e5f7a68d-7b0f-4305-984b-974f677a150b";
    const CLUSTER_UUID: &str = "b7e6c5a0-2222-4000-8000-000000000002";

    fn display(uuid: &str) -> Display {
        Display {
            uuid: uuid.into(),
            ..Default::default()
        }
    }

    fn hid_device(name: &str, display_uuid: &str) -> HidDevice {
        HidDevice {
            name: name.into(),
            display_uuid: display_uuid.into(),
            ..Default::default()
        }
    }

    #[test]
    fn restricting_to_main_display_preserves_hid_devices_on_other_displays() {
        let main_hid = hid_device("touch", MAIN_UUID);
        let synthetic_hid = hid_device("media keys", CLUSTER_UUID);
        let mut info = InfoMessageResponse {
            displays: vec![display(MAIN_UUID), display(CLUSTER_UUID)],
            hid_devices: vec![main_hid.clone(), synthetic_hid.clone()],
            ..Default::default()
        };

        restrict_to_main_display(&mut info);

        assert_eq!(info.displays, vec![display(MAIN_UUID)]);
        assert_eq!(info.hid_devices, vec![main_hid, synthetic_hid]);
    }

    #[test]
    fn restricting_a_single_display_preserves_all_hid_devices() {
        let main_hid = hid_device("touch", MAIN_UUID);
        let synthetic_hid = hid_device("media keys", CLUSTER_UUID);
        let mut info = InfoMessageResponse {
            displays: vec![display(MAIN_UUID)],
            hid_devices: vec![main_hid.clone(), synthetic_hid.clone()],
            ..Default::default()
        };

        restrict_to_main_display(&mut info);

        assert_eq!(info.displays, vec![display(MAIN_UUID)]);
        assert_eq!(info.hid_devices, vec![main_hid, synthetic_hid]);
    }
}

/// Translate a CarPlay DisableBluetooth request into a BlueZ target without touching BlueZ.
/// The adapter is supplied by the platform config, not assumed to be hci0.
fn bluetooth_disconnect_target(adapter: &str, device_id: &str) -> Option<(String, MacAddr6)> {
    MacAddr6::from_str(device_id)
        .ok()
        .map(|mac| (adapter.to_owned(), mac))
}

#[cfg(test)]
mod runtime_adapter_tests {
    use super::bluetooth_disconnect_target;

    #[test]
    fn disable_bluetooth_uses_configured_adapter() {
        let (adapter, mac) = bluetooth_disconnect_target("hci2", "12:34:56:78:9a:bc").unwrap();
        assert_eq!(adapter, "hci2");
        assert_eq!(mac.to_string(), "12:34:56:78:9A:BC");
    }

    #[test]
    fn invalid_bluetooth_peer_is_not_disconnected() {
        assert!(bluetooth_disconnect_target("hci2", "not a mac").is_none());
    }
}

#[cfg(test)]
#[path = "car_manager_airplay_tests.rs"]
mod airplay_transaction_tests;
