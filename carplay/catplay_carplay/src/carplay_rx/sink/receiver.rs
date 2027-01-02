use super::session_guard::RestrictedSessionGuard;
use super::verified_audio::VerifiedAudioOffer;
use super::verified_mirror::{MirrorControlOwner, VerifiedMirrorOffer};
use async_trait::async_trait;
use catplay_hap::{HomekitStorage, HomekitStorageRef};

use catplay_iap2_client::{
    CsmRemote,
    tokio::{AsyncClient, AsyncClientDrain},
};
use catplay_mfi::MfiDevice;
use catplay_plist::CachingSerializer;
use catplay_tokio::{TcpHelper, UdpHelper};
use catplay_util::{AsyncShutdown, EventReconciler, EventSink, EventSleeper, futures_xordered::FuturesUnordered, mpsc, spawn_fork};
use futures::future::BoxFuture;
use log::{debug, error, info, trace, warn};
use macaddr::MacAddr6;
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Instant,
};
use std::{sync::Arc, time::Duration};

use crate::{
    audio::codec::{AudioDecoder, AudioEncoder},
    carplay_rx::{
        AirPlayReceiverHandleRef, AirPlayReceiverProfile, AirPlayReceiverSessionError, AirPlayReceiverSinkBox,
        sink::{AirPlayReceiverHandleImpl, AirPlayServerShared, AirPlaySessionGuard},
    },
    cipher::AirPlayStreamEncryption,
    clock::{MediaClockProxy, TimingClient},
    common::{AIRPLAY_SDK_VERSION, AirPlayBonjourEntry, AirPlayEncryptionType, AirPlayFeature, AirPlayStatus},
    events::EventsClient,
    keep_alive::KeepAliveServer,
    modes::AirPlayModeState,
    msg::{
        Command, CommandError, CommandIApSendMessage, ControllerFeature, ExtendedFeature, HevcInfo, InfoMessage, InfoMessageResponse,
        InfoMessageTxtAirPlayResponse, InitialSetup, InitialSetupResponse, Setup, SetupResponse, StreamDescription, StreamDescriptionAudio,
        StreamDescriptionPlayback, StreamDescriptionResponse, StreamDescriptionScreen, StreamFeedback, StreamType, TeardownPayload,
    },
    pairing::{PairingHelperRx, PairingStateRx},
    rtp::RtpReceiver,
    rtsp_frame::{HttpHeader, HttpStatus, RtspError, RtspMethod, RtspMethod::*, RtspQueue, RtspRequest, RtspResponse, RtspResult},
    rtsp_session::{RtspReceiverCallback, RtspReceiverEvent, RtspReceiverEventResult},
    screen::rx::ScreenReceiverSession,
};

#[derive(Default, PartialEq, Debug)]
enum AirPlayReceiverState {
    #[default]
    Pairing,
    InitialSetup,
    PreRecord,
    PostRecord,

    Closed(RtspError),
}

impl AirPlayReceiverState {
    pub fn change(&mut self, next: Self) {
        debug!("State {self:?} -> {next:?}");
        *self = next;
    }
}

#[derive(AsyncShutdown, EventSleeper, EventReconciler)]
#[reconcile_error(RtspError)]
#[reconcile_func(reconcile_close_status, |e: AirPlayReceiverSessionError| RtspError::foreign(e))]
#[reconcile_func(flush_iap2)]
#[reconcile_func(reconcile_event_loop)]
pub struct AirPlayReceiver {
    pub bind_ip: SocketAddr,
    pub peer_ip: SocketAddr,
    iface: String,
    mac_addr: MacAddr6,

    #[sleep]
    event_loop: FuturesUnordered<BoxFuture<'static, ()>>,
    task_queue_tx: mpsc::UnboundedSender<BoxFuture<'static, ()>>,
    #[sleep]
    task_queue_rx: mpsc::UnboundedReceiver<BoxFuture<'static, ()>>,

    #[sleep]
    #[shutdown]
    sink: AirPlayReceiverSinkBox,
    sink_had_init: bool,

    shared: AirPlayServerShared,
    pub lock: Option<AirPlaySessionGuard>,

    pub homekit: HomekitStorageRef,
    pub pairing: PairingHelperRx,

    state: AirPlayReceiverState,
    mirror_offer: Option<tokio::sync::oneshot::Sender<VerifiedMirrorOffer>>,
    mirror_control: Option<MirrorControlOwner>,
    audio_offer: Option<tokio::sync::oneshot::Sender<VerifiedAudioOffer>>,
    mirror_stream_id: Option<u64>,
    stream_encryption: AirPlayStreamEncryption,
    #[sleep]
    #[reconcile(|e: AirPlayReceiverSessionError| RtspError::foreign(e))]
    #[shutdown]
    streams: Streams,

    #[sleep]
    close_pending_rx: mpsc::Receiver<RtspError>,
    close_pending_tx: mpsc::Sender<RtspError>,

    wireless: bool,

    modes: AirPlayModeState,
    profile: AirPlayReceiverProfile,
    features: AirPlayFeature,
    serializer: CachingSerializer,
    start: Instant,
    pinned_carplay: bool,
    #[sleep]
    enrollment_check: Option<catplay_hap::PairingRevocation>,
    // Hold the reservation until streams and sink are shut down/dropped.
    initial_reservation: Option<RestrictedSessionGuard>,
}

#[derive(Default, AsyncShutdown, EventSleeper, EventReconciler)]
#[reconcile_error(AirPlayReceiverSessionError)]
#[reconcile_func(reconcile_iap2)]
struct Streams {
    #[sleep]
    #[reconcile(AirPlayReceiverSessionError::KeepAlive)]
    keep_alive_socket: Option<UdpHelper<1500, 0, KeepAliveServer>>,
    #[sleep]
    #[reconcile(AirPlayReceiverSessionError::Events)]
    event_socket: Option<TcpHelper<EventsClient>>,
    #[sleep]
    #[reconcile(AirPlayReceiverSessionError::Timing)]
    timing_socket: Option<UdpHelper<1500, 0, TimingClient>>,
    media_clock: Option<MediaClockProxy>,

    #[sleep]
    #[shutdown(take)]
    // #[reconcile(AirPlayReceiverSessionError::Screen)]
    screen: Option<TcpHelper<ScreenReceiverSession>>,
    #[sleep]
    #[shutdown(take)]
    alt_screen: Option<TcpHelper<ScreenReceiverSession>>,
    #[shutdown(take)]
    #[sleep]
    #[reconcile(AirPlayReceiverSessionError::Rtp)]
    main_audio: Option<RtpReceiver>,
    #[shutdown(take)]
    #[sleep]
    #[reconcile(AirPlayReceiverSessionError::Rtp)]
    alt_audio: Option<RtpReceiver>,

    event_rtsp: Option<RtspQueue>,

    #[sleep]
    #[shutdown(take)]
    iap2: Option<AsyncClient>,
    #[sleep]
    iap2_drain: Option<AsyncClientDrain>,

    handle: Option<AirPlayReceiverHandleRef>,
}

impl Streams {
    /// The iAP2 tunnel only carries optional metadata: its failure closes the tunnel, never CarPlay.
    async fn reconcile_iap2(&mut self) -> Result<(), AirPlayReceiverSessionError> {
        if let Some(iap2) = self.iap2.as_mut()
            && let Err(err) = iap2.reconcile().await
        {
            warn!("iAP2 session over CarPlay failed, closing it and keeping CarPlay running: {err}");
            self.iap2.take();
            self.iap2_drain.take();
        }
        Ok(())
    }
}

#[async_trait]
impl EventSink<RtspReceiverEvent<'_>, RtspReceiverEventResult> for AirPlayReceiver {
    async fn on_event<'a>(&mut self, event: RtspReceiverEvent<'a>) -> RtspReceiverEventResult {
        #[cfg(debug_assertions)]
        if !self.strict_control() {
            trace!("Received event: {event:?}");
        }

        match event {
            RtspReceiverEvent::SetBindIp(bind_ip) => self.bind_ip = bind_ip,
            RtspReceiverEvent::SetPeerIp(peer_ip) => self.peer_ip = peer_ip,
            RtspReceiverEvent::Request { request, response } => {
                if let Err(err) = self.process_request(request, response).await {
                    if self.pinned_carplay() && matches!(self.state, AirPlayReceiverState::Closed(_)) {
                        return RtspReceiverEventResult::disconnect(Err(err));
                    }
                    return if let Some(key) = self.pairing.transition_pending_to_encrypted() {
                        self.state.change(AirPlayReceiverState::InitialSetup);
                        RtspReceiverEventResult::encrypt(Err(err), key)
                    } else {
                        RtspReceiverEventResult::new(Err(err))
                    };
                }

                if self.check_pinned_enrollment().is_err() {
                    return RtspReceiverEventResult::disconnect(Err(RtspError::NotEncrypted));
                }
                let pending_encryption = self.pinned_carplay() && matches!(self.pairing.state, PairingStateRx::PendingEncrypt { .. });
                return if let Some(key) = self.pairing.transition_pending_to_encrypted() {
                    self.state.change(AirPlayReceiverState::InitialSetup);
                    if self.check_pinned_enrollment().is_err() {
                        return RtspReceiverEventResult::disconnect(Err(RtspError::NotEncrypted));
                    }
                    RtspReceiverEventResult::encrypt_ready(key)
                } else if pending_encryption || self.check_pinned_enrollment().is_err() {
                    self.state = AirPlayReceiverState::Closed(RtspError::NotEncrypted);
                    RtspReceiverEventResult::disconnect(Err(RtspError::NotEncrypted))
                } else {
                    RtspReceiverEventResult::ready()
                };
            }
            RtspReceiverEvent::Eof(err) => {
                warn!("Observed EOF on RTSP stream! {err:?}");
                self.mirror_control.take();
                self.mirror_offer.take();
                self.audio_offer.take();
                self.shutdown().await;
            }
        }

        RtspReceiverEventResult::noop()
    }
}

impl RtspReceiverCallback for AirPlayReceiver {
    fn strict_control(&self) -> bool {
        self.pinned_carplay() || self.pairing.is_verify_only()
    }
}

impl Drop for AirPlayReceiver {
    fn drop(&mut self) {
        debug!(
            "AirPlayReceiver {}<->{} dropped in state {:?}",
            self.bind_ip, self.peer_ip, self.state
        );
    }
}

impl AirPlayReceiver {
    const ALLOW_PAIR_SETUP_DOWNGRADE: bool = true;
    const TCP_REVERSE_CONN_TIMEOUT: Duration = Duration::from_millis(2000);
    const CARPLAY_FORCE_HEVC: bool = false;
    const APPLETV_FORCE_HEVC: bool = true;

    pub fn new(
        iface: &str,
        mac_addr: MacAddr6,
        homekit: Arc<dyn HomekitStorage>,
        mfi: Option<Arc<dyn MfiDevice>>,
        shared: AirPlayServerShared,
        sink: AirPlayReceiverSinkBox,
        profile: AirPlayReceiverProfile,
    ) -> Self {
        let pairing = PairingHelperRx::new(homekit.clone(), mfi);
        let (close_pending_tx, close_pending_rx) = mpsc::channel(1);

        let event_loop = mpsc::unbounded();

        AirPlayReceiver {
            bind_ip: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
            peer_ip: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
            iface: iface.into(),
            mac_addr,

            event_loop: Default::default(),
            task_queue_tx: event_loop.0,
            task_queue_rx: event_loop.1,

            shared,
            lock: None,

            homekit,
            pairing,

            streams: Streams::default(),
            sink,
            sink_had_init: false,

            state: AirPlayReceiverState::InitialSetup, /*Pairing*/
            mirror_offer: None,
            mirror_control: None,
            audio_offer: None,
            mirror_stream_id: None,
            stream_encryption: AirPlayStreamEncryption::Unconfigured,
            close_pending_rx,
            close_pending_tx,
            wireless: true, // TODO
            modes: Default::default(),
            profile,
            features: Self::features(profile),
            serializer: CachingSerializer::default(),
            start: Instant::now(),
            pinned_carplay: false,
            enrollment_check: None,
            initial_reservation: None,
        }
    }

    /// Offline integration hook for the pre-enrolled AppleTV control
    /// profile. Keep the legacy CarPlay profile untouched. The restricted
    /// control connection deliberately does not yet permit media SETUP:
    /// an actual native media owner and transport revocation are required.
    pub fn with_verified_mirror_controller(mut self, controller: uuid::Uuid) -> RtspResult<Self> {
        if self.profile != AirPlayReceiverProfile::AppleTV {
            return Err(RtspError::ProtocolViolation("restricted mirror requires AppleTV profile"));
        }
        self.pairing = PairingHelperRx::new_verify_only(self.homekit.clone(), controller)?;
        self.state = AirPlayReceiverState::Pairing;
        self.features = Self::restricted_features(false, false);
        Ok(self)
    }

    /// Offline construction hook for an explicitly enrolled CarPlay peer.
    /// This does not enable any listener or shared wireless activation.
    pub fn with_pinned_carplay_controller(mut self, controller: uuid::Uuid, key: [u8; 32]) -> RtspResult<Self> {
        self.pin_carplay_controller(controller, key)?;
        Ok(self)
    }

    // Listener factories cannot return Result. A stale enrollment must
    // construct a closed strict connection, never a legacy fallback.
    pub(super) fn pin_carplay_controller(&mut self, controller: uuid::Uuid, key: [u8; 32]) -> RtspResult<()> {
        if self.profile != AirPlayReceiverProfile::CarPlay || self.sink_had_init || self.pinned_carplay {
            return Err(RtspError::ProtocolViolation("pinned CarPlay requires a fresh CarPlay receiver"));
        }
        self.pinned_carplay = true;
        self.state = AirPlayReceiverState::Closed(RtspError::NotEncrypted);
        let enrollment = self.homekit.subscribe_revocation(&controller, &key)
            .ok_or(RtspError::NotEncrypted)?;
        self.install_pinned_enrollment(controller, key, enrollment)
    }

    pub(super) fn pin_carplay_controller_with_enrollment(&mut self, controller: uuid::Uuid, key: [u8;32], enrollment: catplay_hap::PairingRevocation) -> RtspResult<()> {
        if self.profile != AirPlayReceiverProfile::CarPlay || self.sink_had_init || self.pinned_carplay {
            return Err(RtspError::ProtocolViolation("pinned CarPlay requires a fresh CarPlay receiver"));
        }
        self.reject_pinned_carplay();
        self.install_pinned_enrollment(controller, key, enrollment)
    }

    fn install_pinned_enrollment(&mut self, controller: uuid::Uuid, key: [u8;32], enrollment: catplay_hap::PairingRevocation) -> RtspResult<()> {
        if enrollment.revoked() { return Err(RtspError::NotEncrypted); }
        self.pairing = PairingHelperRx::new_verify_only_pinned(self.homekit.clone(), controller, key)?;
        self.enrollment_check = Some(enrollment);
        self.state = AirPlayReceiverState::Pairing;
        self.check_pinned_enrollment()?;
        Ok(())
    }

    // The factory uses this for a candidate listener that is not yet
    // committed. Never re-open the same socket after activation.
    pub(super) fn reject_pinned_carplay(&mut self) {
        self.pinned_carplay = true;
        self.state = AirPlayReceiverState::Closed(RtspError::NotEncrypted);
        self.enrollment_check = None;
    }

    fn pinned_carplay(&self) -> bool {
        self.pinned_carplay
    }

    fn check_pinned_enrollment(&mut self) -> RtspResult<()> {
        if self.pinned_carplay() && !matches!(self.state, AirPlayReceiverState::Closed(_)) {
            let revoked = self.enrollment_check.as_ref().is_none_or(|watch| watch.revoked());
            let unauthenticated = !matches!(self.state, AirPlayReceiverState::Pairing)
                && self.pairing.verified_controller().is_none();
            if revoked || unauthenticated {
                self.state = AirPlayReceiverState::Closed(RtspError::NotEncrypted);
                self.enrollment_check = None;
                return Err(RtspError::NotEncrypted);
            }
        }
        Ok(())
    }

    fn reserve_initial_setup(&mut self) -> RtspResult<()> {
        if !self.pinned_carplay() { return Ok(()); }
        self.check_pinned_enrollment()?;
        if self.pairing.verified_controller().is_none() {
            return Err(RtspError::NotEncrypted);
        }
        if self.initial_reservation.is_some() || self.shared.borrow().is_some() {
            return Err(HttpStatus::NotEnoughBandwidth.into());
        }
        self.initial_reservation = Some(self.shared.lock_restricted().ok_or(HttpStatus::NotEnoughBandwidth)?);
        Ok(())
    }

    /// Opt-in, single-use receiver handoff for a trusted local owner.
    /// The legacy constructor remains unable to negotiate mirror media.
    pub fn with_verified_mirror_offer(
        mut self,
        controller: uuid::Uuid,
        offer: tokio::sync::oneshot::Sender<VerifiedMirrorOffer>,
    ) -> RtspResult<Self> {
        self = self.with_verified_mirror_controller(controller)?;
        self.mirror_offer = Some(offer);
        self.features = Self::restricted_features(true, false);
        Ok(self)
    }

    /// Optional, separate one-shot audio offer, only alongside a
    /// configured verified mirror owner. Default remains video-only.
    pub fn with_verified_audio_offer(mut self, offer: tokio::sync::oneshot::Sender<VerifiedAudioOffer>) -> RtspResult<Self> {
        if !self.pairing.is_verify_only() || self.mirror_offer.is_none() || self.audio_offer.is_some() {
            return Err(RtspError::ProtocolViolation("audio requires verified mirror owner"));
        }
        self.audio_offer = Some(offer);
        self.features = Self::restricted_features(true, true);
        Ok(self)
    }

    async fn restricted_setup(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if self.mirror_offer.is_none() && self.audio_offer.is_none() {
            return Err(HttpStatus::NotImplemented.into());
        }
        let (controller, key) = self
            .pairing
            .verified_identity()
            .ok_or(RtspError::NotEncrypted)?;
        let secret = self
            .pairing
            .shared_secret()
            .ok_or(RtspError::NotEncrypted)?;
        if self.state == AirPlayReceiverState::InitialSetup {
            // No legacy sink initialization, audio, MFi, or FairPlay
            // media decryption. Only paired ChaCha mirror sessions.
            let data: InitialSetup = req.get_plist()?;
            if data.timing_port == 0
                || data.et.is_some()
                || data.ekey.is_some()
                || data.eiv.is_some()
                || data.update_session_request
                || data.streams.as_ref().is_some_and(|s| !s.is_empty())
                || !data.is_screen_mirroring_session
                || data.timing_protocol.as_ref().is_some_and(|p| p != "NTP")
            {
                return Err(RtspError::ProtocolViolation("unsupported restricted initial SETUP"));
            }
            if crate::screen::rx::MediaPeerBinding::new(self.bind_ip, self.peer_ip).is_none() {
                return Err(RtspError::ProtocolViolation("invalid control endpoints"));
            }
            let reservation = self
                .shared
                .lock_restricted()
                .ok_or(RtspError::StreamConflict(StreamType::Screen))?;
            let control = MirrorControlOwner::new(self.homekit.clone(), controller, key, reservation)?;
            let mut remote = self.peer_ip;
            remote.set_port(data.timing_port);
            let (timing, clock) = TimingClient::new_restricted();
            let (timing, bind, _) = UdpHelper::connect(remote, timing)?;
            resp.set_plist(InitialSetupResponse {
                event_port: 0,
                keep_alive_port: None,
                streams: None,
                timing_port: bind.port(),
                enabled_features: Vec::new(),
            })?;
            self.streams.timing_socket = Some(timing);
            self.streams.media_clock = Some(clock);
            self.mirror_control = Some(control);
            self.state.change(AirPlayReceiverState::PreRecord);
            return Ok(());
        }
        if !matches!(self.state, AirPlayReceiverState::PreRecord | AirPlayReceiverState::PostRecord) {
            return Err(RtspError::ProtocolViolation("restricted SETUP state"));
        }
        let setup: Setup = req.get_plist()?;
        if let [StreamDescription::Audio(audio)] = setup.streams.as_slice() {
            if self.audio_offer.is_none() || self.mirror_stream_id.is_none() || self.mirror_stream_id == Some(audio.stream_connection_id) {
                return Err(RtspError::ProtocolViolation("audio requires distinct verified mirror stream"));
            }
            let trust = self
                .mirror_control
                .as_ref()
                .ok_or(RtspError::NotEncrypted)?
                .trust();
            let clock = self
                .streams
                .media_clock
                .as_ref()
                .ok_or(RtspError::Closed)?
                .boxed();
            let offer = VerifiedAudioOffer::bind(self.bind_ip, self.peer_ip, trust, secret, audio, clock)?;
            resp.set_plist(SetupResponse {
                streams: vec![offer.response()?],
            })?;
            self.audio_offer
                .take()
                .ok_or(RtspError::Closed)?
                .send(offer)
                .map_err(|_| RtspError::Closed)?;
            return Ok(());
        }
        if self.mirror_offer.is_none() || self.mirror_stream_id.is_some() {
            return Err(HttpStatus::NotImplemented.into());
        }
        let [StreamDescription::Screen(screen)] = setup.streams.as_slice() else {
            return Err(RtspError::ProtocolViolation("one mirror screen required"));
        };
        if screen.stream_type != StreamType::Screen || screen.stream_connection_id == 0 {
            return Err(RtspError::ProtocolViolation("invalid mirror stream"));
        }
        let trust = self
            .mirror_control
            .as_ref()
            .ok_or(RtspError::NotEncrypted)?
            .trust();
        let clock = self
            .streams
            .media_clock
            .as_ref()
            .ok_or(RtspError::Closed)?
            .boxed();
        let offer = VerifiedMirrorOffer::bind(self.bind_ip, self.peer_ip, trust, secret, screen.stream_connection_id, clock).await?;
        let port = offer.port()?;
        resp.set_plist(SetupResponse {
            streams: vec![StreamDescriptionResponse::new_screen(StreamType::Screen, port)],
        })?;
        self.mirror_offer
            .take()
            .ok_or(RtspError::Closed)?
            .send(offer)
            .map_err(|_| RtspError::Closed)?;
        self.mirror_stream_id = Some(screen.stream_connection_id);
        Ok(())
    }

    async fn reconcile_event_loop(&mut self) -> RtspResult<()> {
        if let Some(task) = self.task_queue_rx.take() {
            self.event_loop.push(task);
        }

        self.event_loop.take();
        Ok(())
    }

    async fn reconcile_close_status(&mut self) -> Result<(), AirPlayReceiverSessionError> {
        let _ = self.check_pinned_enrollment();
        if let Some(err) = self.close_pending_rx.take() {
            warn!("Closing receiver as requested: {err}");
            self.state = AirPlayReceiverState::Closed(err);
        }

        if let AirPlayReceiverState::Closed(err) = &self.state {
            self.mirror_control.take();
            self.mirror_offer.take();
            self.audio_offer.take();
            return Err(AirPlayReceiverSessionError::Sink(err.clone()));
        }

        Ok(())
    }

    /// Routes an unpaired request (no encrypted session) may reach on the CarPlay profile.
    ///
    /// `GET`/`POST /info` is unauthenticated discovery, so senders can read capabilities before
    /// pairing. While `ALLOW_PAIR_SETUP_DOWNGRADE` is set, other unpaired routes stay open except
    /// `/command`, which drives the head unit and always requires an encrypted session.
    fn unpaired_route_allowed(method: RtspMethod, url: &str) -> bool {
        let discovery = matches!(method, Get | Post) && url == "/info";
        discovery || (Self::ALLOW_PAIR_SETUP_DOWNGRADE && url != "/command")
    }

    pub async fn process_request(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        let (method, url) = (req.method, req.url.clone());

        if self.pinned_carplay() {
            self.check_pinned_enrollment()?;
            if matches!(self.state, AirPlayReceiverState::Closed(_)) {
                return Err(RtspError::Closed);
            }
            // Discovery remains available before pairing. Neither discovery
            // nor MFi accessory authentication establishes controller identity.
            if matches!(method, Get | Post) && url == "/info" {
                return self.respond_info(req, resp).await;
            }
            if method == Options {
                self.respond_options(req, resp);
                return Ok(());
            }
            if !self.pairing.allow_unpaired(req) {
                return Err(RtspError::NotEncrypted);
            }
            if method == Post && url == "/pair-verify" {
                return self.pairing.respond_pair_verify(req, resp).await;
            }
            if self.pairing.verified_controller().is_none() {
                return Err(RtspError::NotEncrypted);
            }
            if method == Post && matches!(url.as_str(), "/pair-setup" | "/auth-setup" | "/fp-setup") {
                return Err(HttpStatus::Forbidden.into());
            }
        }

        if self.pairing.is_verify_only() && !self.pinned_carplay() {
            if matches!(self.state, AirPlayReceiverState::Closed(_)) {
                return Err(RtspError::Closed);
            }
            // No pairing downgrade, legacy media, FairPlay or commands.
            // Restricted media is only transferred via single-use offers.
            if method == Options {
                resp.set_header(
                    HttpHeader::Public,
                    if self.mirror_offer.is_some() || self.mirror_control.is_some() {
                        "OPTIONS, GET, POST, SETUP, RECORD, TEARDOWN"
                    } else {
                        "OPTIONS, GET, POST"
                    },
                );
                return Ok(());
            }
            if !self.pairing.allow_unpaired(req) {
                self.mirror_control.take();
                self.mirror_offer.take();
                self.audio_offer.take();
                return Err(RtspError::NotEncrypted);
            }
            return match (method, url.as_str()) {
                (Post, "/pair-verify") => self.pairing.respond_pair_verify(req, resp).await,
                (Get | Post, "/info") => self.respond_info(req, resp).await,
                (Setup, _) => self.restricted_setup(req, resp).await,
                (Record, _)
                    if self.mirror_stream_id.is_some()
                        && self
                            .mirror_control
                            .as_ref()
                            .is_some_and(|c| c.trust().valid())
                        && self.state == AirPlayReceiverState::PreRecord =>
                {
                    self.state.change(AirPlayReceiverState::PostRecord);
                    Ok(())
                }
                (Teardown, _) if self.mirror_control.is_some() => {
                    self.mirror_control.take();
                    self.mirror_offer.take();
                    self.audio_offer.take();
                    self.streams.timing_socket.take();
                    self.streams.media_clock.take();
                    self.state
                        .change(AirPlayReceiverState::Closed(RtspError::Closed));
                    Ok(())
                }
                _ => Err(HttpStatus::NotImplemented.into()),
            };
        }

        if self.features.contains(AirPlayFeature::CAR) && !self.pairing.allow_unpaired(req) && !Self::unpaired_route_allowed(method, &url) {
            return Err(RtspError::NotEncrypted);
        }

        match (method, url.as_str()) {
            (Options, _) => self.respond_options(req, resp),
            (GetParameter, _) => self.respond_get_parameter(req, resp)?,
            (SetParameter, _) => self.respond_set_parameter(req, resp)?,

            (Flush, _) => self.respond_flush(req, resp)?,
            (Record, _) => self.respond_record(req, resp).await?,
            (Setup, _) => self.respond_setup(req, resp).await?,
            (Teardown, _) => self.respond_teardown(req, resp).await?,

            // Gets
            (Get, "/info") => self.respond_info(req, resp).await?,
            (Get, "/log") => Err(HttpStatus::NotFound)?,
            (Get, _) => Err(HttpStatus::NotFound)?,

            // Posts
            (Post, "/pair-setup") => self.pairing.respond_pair_setup(req, resp).await?,
            (Post, "/pair-verify") => self.pairing.respond_pair_verify(req, resp).await?,
            (Post, "/auth-setup") => self.pairing.respond_auth_setup(req, resp).await?,
            (Post, "/fp-setup") => self.pairing.respond_fp_setup(req, resp)?,

            (Post, "/command") => self.respond_command(req, resp).await?,
            (Post, "/diag-info") => Err(HttpStatus::NotFound)?,
            (Post, "/feedback") => self.respond_feedback(req, resp)?,
            (Post, "/info") => self.respond_info(req, resp).await?,
            (Post, "/audio-mode") => Err(HttpStatus::Ok)?,
            (Post, _) => Err(HttpStatus::NotFound)?,

            (_, _) => Err(HttpStatus::NotFound)?,
        };

        Ok(())
    }

    fn respond_get_parameter(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if req.get_header(&HttpHeader::ContentType) == Some("text/parameters") {
            let body = String::from_utf8_lossy(&req.payload);
            let mut out = String::new();

            for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
                match line {
                    "volume" => out.push_str("volume: 0.000000\r\n"),
                    _ => {}
                }
            }

            if !out.is_empty() {
                resp.payload.clear();
                resp.payload.extend_from_slice(out.as_bytes());
                resp.set_header(HttpHeader::ContentType, "text/parameters");
            }
        }

        Ok(())
    }

    fn respond_set_parameter(&mut self, req: &RtspRequest, _resp: &mut RtspResponse) -> RtspResult<()> {
        if req.get_header(&HttpHeader::ContentType) == Some("text/parameters") {
            let body = String::from_utf8_lossy(&req.payload);
            warn!("Ignoring AirPlay SET_PARAMETER payload: {}", body.trim_end());
        }

        Ok(())
    }

    fn respond_feedback(&mut self, req: &RtspRequest, _resp: &mut RtspResponse) -> RtspResult<()> {
        crate::unknown_protocol::observe_unknown_plist_keys(
            req.payload.as_ref(),
            crate::msg::plist_keys::STREAM_FEEDBACK_KEYS,
        );
        // Normal CarPlay audio is scheduled by arrival-time pacing against the
        // negotiated latency buffer (RtpPlayer), not by mapping RTP timestamps
        // through the media clock. /feedback is accepted for protocol
        // compatibility; timestamp fields are parsed for diagnostics but do not
        // drive audio PTS scheduling on this path.
        match req.get_plist::<StreamFeedback>() {
            Ok(feedback) => {
                log::trace!(
                    "Accepted /feedback for {:?} stream_id={}: sample_time={:?} timestamp={:?} timestamp_raw_ns={:?} sr={:?}",
                    feedback.stream_type,
                    feedback.stream_connection_id,
                    feedback.sample_time,
                    feedback.timestamp,
                    feedback.timestamp_raw_ns,
                    feedback.sr
                );
            }
            Err(err) => {
                log::trace!("Accepted /feedback without parseable StreamFeedback payload: {err:?}");
            }
        }
        Ok(())
    }

    pub fn features(profile: AirPlayReceiverProfile) -> AirPlayFeature {
        let mut features: AirPlayFeature = AirPlayFeature::empty();

        match profile {
            AirPlayReceiverProfile::CarPlay => {
                features |= AirPlayFeature::AUDIO;
                // features |= AirPlayFeature::REDUNDANT_AUDIO;
                features |= AirPlayFeature::AUDIO_AES_128_MFI_SAP_V1;
                features |= AirPlayFeature::AUDIO_PCM;
                features |= AirPlayFeature::AUDIO_UNENCRYPTED;
                features |= AirPlayFeature::SCREEN;
                features |= AirPlayFeature::ROTATE;
                features |= AirPlayFeature::UNIFIED_BONJOUR;
                features |= AirPlayFeature::CAR;
                features |= AirPlayFeature::CARPLAY_CONTROL;
                features |= AirPlayFeature::HK_PAIRING_AND_ENCRYPT;

                features |= AirPlayFeature::AUDIO_AAC_LC;
            }
            AirPlayReceiverProfile::AppleTV => {
                features |= AirPlayFeature::AUDIO;
                // features |= AirPlayFeature::REDUNDANT_AUDIO;
                // features |= AirPlayFeature::AUDIO_AES_128_MFI_SAP_V1;
                features |= AirPlayFeature::AUDIO_PCM;
                features |= AirPlayFeature::AUDIO_UNENCRYPTED;
                features |= AirPlayFeature::SCREEN;
                features |= AirPlayFeature::ROTATE;
                features |= AirPlayFeature::UNIFIED_BONJOUR;
                // features |= AirPlayFeature::CAR;
                // features |= AirPlayFeature::CARPLAY_CONTROL;
                // features |= AirPlayFeature::HK_PAIRING_AND_ENCRYPT; // can be enabled for testing

                features |= AirPlayFeature::AUDIO_AAC_LC;
                features |= AirPlayFeature::AUDIO_AAC_ELD;
                features |= AirPlayFeature::AUDIO_ALAC;
                // features |= AirPlayFeature::FPSAP_V2PT5_AES_GCM;
                features |= AirPlayFeature::VIDEO_FAIRPLAY;
                features |= AirPlayFeature::AUTHENTICATION4;

                if Self::APPLETV_FORCE_HEVC {
                    features |= AirPlayFeature::SUPPORTS_SCREEN_MULTI_CODEC; // can be enabled for testing
                }
            }
        }

        features
    }

    fn restricted_features(screen: bool, audio: bool) -> AirPlayFeature {
        let mut features = AirPlayFeature::HK_PAIRING_AND_ENCRYPT;
        if screen {
            features |= AirPlayFeature::SCREEN;
        }
        if screen && audio {
            features |= AirPlayFeature::AUDIO | AirPlayFeature::AUDIO_PCM;
        }
        features
    }
    /// Offline descriptor only; no registration or listener. Use the
    /// exact same capability profile as the restricted RTSP info handler.
    pub fn restricted_bonjour(homekit: HomekitStorageRef, device_id: MacAddr6, screen: bool, audio: bool) -> AirPlayBonjourEntry {
        let mut entry = Self::bonjour(AirPlayReceiverProfile::AppleTV, homekit, device_id);
        entry.features = Self::restricted_features(screen, audio);
        entry.flags = if screen && audio {
            AirPlayStatus::AUDIO
        } else {
            AirPlayStatus::empty()
        };
        entry.deviceid = device_id.to_string();
        // No FairPlay media or password-based enrollment.
        entry.vv.clear();
        entry.pw.clear();
        entry
    }

    pub fn bonjour(profile: AirPlayReceiverProfile, homekit: HomekitStorageRef, device_id: MacAddr6) -> AirPlayBonjourEntry {
        pub const AIRPLAY_MODEL_BRAND_CARPLAY: &str = "CarPlay";
        pub const AIRPLAY_MODEL_BRAND_MIRROR: &str = "AppleTV3,2";

        pub const AIRPLAY_PROTO_VERS: &str = "1.0";

        AirPlayBonjourEntry {
            srcvers: AIRPLAY_SDK_VERSION.into(),
            pi: Some(homekit.device_id()),
            pk: homekit.public_key_as_hex(),
            protovers: AIRPLAY_PROTO_VERS.into(),
            model: match profile {
                AirPlayReceiverProfile::CarPlay => AIRPLAY_MODEL_BRAND_CARPLAY,
                AirPlayReceiverProfile::AppleTV => AIRPLAY_MODEL_BRAND_MIRROR,
            }
            .into(),
            features: AirPlayReceiver::features(profile),
            flags: AirPlayStatus::AUDIO,
            deviceid: match profile {
                AirPlayReceiverProfile::CarPlay => format!("{}", device_id),
                AirPlayReceiverProfile::AppleTV => format!("{}_atv", device_id),
            },

            vv: match profile {
                AirPlayReceiverProfile::CarPlay => "".into(),
                AirPlayReceiverProfile::AppleTV => "2".into(),
            },
            pw: match profile {
                AirPlayReceiverProfile::CarPlay => "".into(),
                AirPlayReceiverProfile::AppleTV => "false".into(),
            },
            // ..Default::default()
        }
    }

    // RTSP handlers start

    fn respond_options(&self, _req: &RtspRequest, resp: &mut RtspResponse) {
        resp.set_header(
            HttpHeader::Public,
            "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, POST, GET, PUT, GET_PARAMETER, SET_PARAMETER",
        );
    }

    fn respond_flush(&mut self, _req: &RtspRequest, _resp: &mut RtspResponse) -> RtspResult<()> {
        if self.state != AirPlayReceiverState::PostRecord {
            return Err(HttpStatus::NotAcceptable)?;
        }

        Err(HttpStatus::NotAcceptable.into())
    }

    async fn respond_record(&mut self, _req: &RtspRequest, _resp: &mut RtspResponse) -> RtspResult<()> {
        if self.state != AirPlayReceiverState::PreRecord {
            return Err(HttpStatus::NotAcceptable)?;
        }

        self.state.change(AirPlayReceiverState::PostRecord);
        // Session has formally started
        info!("Session starting as RECORD was requested");
        self.sink.on_record().await
    }

    async fn respond_teardown(&mut self, req: &RtspRequest, _resp: &mut RtspResponse) -> RtspResult<()> {
        crate::unknown_protocol::observe_unknown_plist_keys(req.payload.as_ref(), crate::msg::plist_keys::TEARDOWN_KEYS);
        let data: TeardownPayload = req.get_plist()?;

        let teardown_session = data.streams.is_empty();
        if teardown_session {
            info!("Session TEARDOWN was requested!");
            if let Err(err) = self.sink.teardown_playback(None).await {
                debug!("Playback teardown on session TEARDOWN not proxied: {err:?}");
            }
            let _ = self.close_pending_tx.try_send(RtspError::Teardown);
            return Ok(());
        }

        for stream in data.streams {
            info!("Performing teardown of {:?}", stream.stream_type);
            let playback_stream_id = stream.stream_id;

            let mut matched = false;
            match stream.stream_type {
                StreamType::GeneralAudio | StreamType::MainAudio | StreamType::MainHighAudio => {
                    if let Some(mut audio) = self.streams.main_audio.take() {
                        audio.shutdown().await;
                        matched = true;
                    }
                }
                StreamType::AltAudio => {
                    if let Some(mut audio) = self.streams.alt_audio.take() {
                        audio.shutdown().await;
                        matched = true;
                    }
                }
                StreamType::Screen => {
                    if let Some(mut screen) = self.streams.screen.take() {
                        screen.shutdown().await;
                        matched = true;
                    }
                }
                StreamType::AltScreen => {
                    if let Some(mut screen) = self.streams.alt_screen.take() {
                        screen.shutdown().await;
                        matched = true;
                    }
                }
                StreamType::Invalid => {
                    crate::unknown_protocol::record_key("airplay", "stream_type", "invalid");
                }
                StreamType::BufferedAudio => {}
                StreamType::VideoPlayback => {
                    self.sink.teardown_playback(playback_stream_id).await?;
                    matched = true;
                }
            }

            if !matched {
                warn!("No match for stream type {:?} during teardown", stream.stream_type);
            }
        }

        Ok(())
    }

    async fn respond_info(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        crate::unknown_protocol::observe_unknown_plist_keys(req.payload.as_ref(), crate::msg::plist_keys::INFO_KEYS);
        let restricted = self.pairing.is_verify_only() && !self.pinned_carplay();
        let bon = if restricted {
            Self::restricted_bonjour(
                self.homekit.clone(),
                self.mac_addr,
                self.features.contains(AirPlayFeature::SCREEN),
                self.features.contains(AirPlayFeature::AUDIO),
            )
        } else {
            Self::bonjour(self.profile, self.homekit.clone(), self.mac_addr)
        };

        if let Ok(info) = req.get_plist::<InfoMessage>()
            && info
                .qualifier
                .as_ref()
                .is_some_and(|q| q.iter().any(|v| v == "txtAirPlay"))
        {
            return resp.set_plist(InfoMessageTxtAirPlayResponse {
                txt_airplay: bon.to_rtsp_info_string().into(),
            });
        }

        let mut r = InfoMessageResponse {
            status_flags: bon.flags,
            features: self.features,
            extended_features: if self.profile == AirPlayReceiverProfile::CarPlay {
                vec![ExtendedFeature::EnhancedRequestCarUI, ExtendedFeature::VocoderInfo]
            } else {
                vec![]
            },
            device_id: bon.deviceid,
            firmware_revision: "1.0".into(),
            hardware_revision: "1.0".into(),
            keep_alive_low_power: !restricted,
            manufacturer: "unknown".into(),
            model: if self.profile == AirPlayReceiverProfile::CarPlay {
                "CatPlay".into()
            } else {
                "AppleTV3,2".into()
            },
            name: if self.profile == AirPlayReceiverProfile::CarPlay {
                "CarPlay".into()
            } else {
                "CatPlay AirPlay".into()
            },
            source_version: AIRPLAY_SDK_VERSION.into(),

            ..Default::default()
        };

        if restricted {
            // Never invoke legacy sink hooks or advertise their audio,
            // HID, iAP2 or CarPlay capabilities in the restricted path.
            if self.features.contains(AirPlayFeature::AUDIO) {
                use crate::msg::{AudioFormat, AudioFormatStruct, AudioType};
                for audio_type in [AudioType::Default, AudioType::Media] {
                    r.audio_formats.push(AudioFormatStruct {
                        audio_input_formats: None,
                        audio_output_formats: Some(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO),
                        stream_type: StreamType::MainAudio,
                        audio_type: Some(audio_type),
                    });
                }
            }
            return resp.set_plist(r);
        }

        r.modes = self.sink.init_modes();

        Self::setup_audio_defaults(&mut r);

        self.sink.on_info(&mut r).await;
        self.modes = AirPlayModeState::new(&r.modes);

        // Phase 1 (#629): default-off dual gate. Never advertise view-area declaration unless
        // both env gate and explicit opt-in are enabled.
        if !crate::msg::view_area_declaration_enabled(false) {
            for display in &mut r.displays {
                display.clear_view_area_declaration();
            }
        }

        if self.features.contains(AirPlayFeature::CAR) && Self::CARPLAY_FORCE_HEVC {
            r.hevc_info.replace(HevcInfo::default());
        }
        resp.set_plist(r)
    }

    async fn respond_setup(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        match self.state {
            AirPlayReceiverState::InitialSetup => {
                self.reserve_initial_setup()?;
                let result = self.respond_setup_initial(req, resp).await;
                if self.pinned_carplay() && result.is_err() {
                    // Do not retry a partially initialized strict session.
                    self.state = AirPlayReceiverState::Closed(RtspError::Closed);
                }
                return result;
            }
            AirPlayReceiverState::PreRecord | AirPlayReceiverState::PostRecord => {}
            _ => return Err(HttpStatus::BadRequest)?,
        }

        crate::unknown_protocol::observe_unknown_plist_keys(req.payload.as_ref(), crate::msg::plist_keys::SETUP_KEYS);
        let data: Setup = req.get_plist()?;
        debug!("plist data: {data:?}");

        let mut streams_resp = SetupResponse::default();
        for stream in data.streams {
            self.check_pinned_enrollment()?;
            let sdr = self.setup_stream(stream).await?;
            self.check_pinned_enrollment()?;
            streams_resp.streams.push(sdr);
        }

        resp.set_plist(streams_resp)
    }

    async fn init_iap2(&mut self, _handle: AirPlayReceiverHandleRef) {
        let Some(_sink) = self.sink.open_iap2().await else {
            return;
        };

        if !self.wireless {
            return;
        }

        let (client, drain) = AsyncClient::new(false, CsmRemote::airplay(), _sink);
        self.streams.iap2_drain.replace(drain);
        self.streams.iap2.replace(client);
    }

    async fn flush_iap2(&mut self) -> RtspResult<()> {
        if let Some(handle) = self.streams.handle.as_mut()
            && let Some(drain) = self.streams.iap2_drain.as_mut()
            && let Some(packet) = drain.take()
        {
            debug!("Forwarding iAP2 packet");
            handle.send_command_and_forget(Command::IApSendMessage(CommandIApSendMessage {
                data: packet.into_inner().into(),
            }));
        }

        Ok(())
    }

    async fn setup_screen(&mut self, stream: StreamDescriptionScreen) -> RtspResult<StreamDescriptionResponse> {
        let stream_type = stream.stream_type;
        let existing = match stream_type {
            StreamType::Screen => &self.streams.screen,
            StreamType::AltScreen => &self.streams.alt_screen,
            _ => {
                if stream_type == StreamType::Invalid {
                    crate::unknown_protocol::record_key("airplay", "stream_type", "invalid");
                }
                return Err(RtspError::Code(HttpStatus::NotAcceptable));
            }
        };

        if existing.is_some() {
            error!("Attempted to create video sink without TEARDOWN of previous one!");
            return Err(HttpStatus::BadRequest)?;
        }

        info!(
            "Opening screen stream with type {:?} latency {:?} uuid {:?}",
            stream_type, stream.latency_ms, stream.uuid
        );

        let latency = Duration::from_millis(stream.latency_ms.unwrap_or(0));
        let screen_sink = match stream_type {
            StreamType::AltScreen => {
                self.sink
                    .open_alt_screen(latency, stream.uuid.clone())
                    .await
            }
            _ => self.sink.open_screen(latency).await,
        };
        let mut screen_sink = match screen_sink {
            Ok(sink) => sink,
            Err(err) => {
                error!("Failed to open video sink: {err}");
                return Err(RtspError::Code(HttpStatus::InternalServerError));
            }
        };

        if let Err(err) = screen_sink.init().await {
            error!("Failed to initialize video sink: {err}");
            return Err(RtspError::Code(HttpStatus::InternalServerError));
        }

        let Some(media_clock) = self.streams.media_clock.as_ref() else {
            return Err(RtspError::Code(HttpStatus::InternalServerError));
        };

        let mut bind_ip = self.bind_ip;
        bind_ip.set_port(0);

        let recv = ScreenReceiverSession::new(
            self.stream_encryption,
            stream.stream_connection_id,
            latency,
            screen_sink,
            media_clock.boxed(),
        );

        let (helper, local) = spawn_fork("screen_rx", move || {
            TcpHelper::accept_timeout(bind_ip, Self::TCP_REVERSE_CONN_TIMEOUT, recv)
        })?;
        match stream_type {
            StreamType::AltScreen => self.streams.alt_screen.replace(helper),
            _ => self.streams.screen.replace(helper),
        };

        Ok(StreamDescriptionResponse::new_screen(stream_type, local.port()))
    }

    async fn setup_audio(&mut self, mut stream: StreamDescriptionAudio) -> RtspResult<StreamDescriptionResponse> {
        // Bounded redacted request summary: no ports, connection IDs or payload.
        info!(
            "iPhone audio SETUP request: stream_type={:?} audio_type={:?} audio_format={}:0x{:x} input={} latency_ms={}",
            stream.stream_type,
            stream.audio_type,
            stream.audio_format.debug_label(),
            stream.audio_format.bits(),
            stream.input,
            stream.audio_latency_ms
        );
        let audio_stream = match stream.stream_type {
            StreamType::GeneralAudio | StreamType::MainAudio | StreamType::MainHighAudio => &mut self.streams.main_audio,
            StreamType::AltAudio => &mut self.streams.alt_audio,
            _ => {
                if stream.stream_type == StreamType::Invalid {
                    crate::unknown_protocol::record_key("airplay", "stream_type", "invalid");
                }
                warn!(
                    "iPhone audio SETUP rejected: reason=unsupported_stream_type stream_type={:?}",
                    stream.stream_type
                );
                return Err(RtspError::Code(HttpStatus::NotAcceptable));
            }
        };

        if audio_stream.is_some() {
            warn!(
                "iPhone audio SETUP rejected: reason=stream_already_active stream_type={:?}",
                stream.stream_type
            );
            error!("Attempted to start audio stream without TEARDOWN of previous one!");
            return Err(RtspError::Code(HttpStatus::NotAcceptable));
        }

        let audio_type = stream.audio_type;
        let mut record_codec = None;
        let mut record_sink = None;

        // Sanity: clamp to 32..2000ms to prevent insane memory allocations
        stream.audio_latency_ms = stream.audio_latency_ms.clamp(32, 2000);
        let latency = Duration::from_millis(stream.audio_latency_ms);

        let codec = match RtpReceiver::init_codec(&stream) {
            Ok(v) => v,
            Err(err) => {
                warn!(
                    "iPhone audio SETUP failed: reason=codec_init stream_type={:?} audio_type={:?} audio_format={}:0x{:x}",
                    stream.stream_type,
                    stream.audio_type,
                    stream.audio_format.debug_label(),
                    stream.audio_format.bits()
                );
                error!("Failed to init audio codec: {err}");
                return Err(err);
            }
        };

        let sink = match self
            .sink
            .open_audio(
                latency,
                stream.stream_type,
                audio_type,
                stream.audio_format,
                codec.output_type(),
                stream.input,
            )
            .await
        {
            Ok(sink) => sink,
            Err(err) => {
                warn!(
                    "iPhone audio SETUP failed: reason=open_audio stream_type={:?} audio_type={:?} audio_format={}:0x{:x} input={}",
                    stream.stream_type,
                    stream.audio_type,
                    stream.audio_format.debug_label(),
                    stream.audio_format.bits(),
                    stream.input
                );
                error!("Failed to open audio sink: {err}");
                return Err(RtspError::Code(HttpStatus::InternalServerError));
            }
        };

        if stream.input {
            warn!(
                "Setting up microphone stream: stream_type={:?} audio_type={:?} audio_format={}:0x{:x} duplex=true",
                stream.stream_type,
                stream.audio_type,
                stream.audio_format.debug_label(),
                stream.audio_format.bits()
            );
            let codec = match RtpReceiver::init_codec_record(&stream) {
                Ok(v) => v,
                Err(err) => {
                    warn!(
                        "iPhone audio SETUP failed: reason=mic_codec_init stream_type={:?} audio_type={:?}",
                        stream.stream_type, stream.audio_type
                    );
                    error!("Failed to init mic audio codec: {err}");
                    return Err(err);
                }
            };

            record_sink.replace(
                match self
                    .sink
                    .open_microphone(stream.stream_type, audio_type, codec.input_type())
                    .await
                {
                    Err(err) => {
                        warn!(
                            "iPhone audio SETUP failed: reason=open_microphone stream_type={:?} audio_type={:?} pending_mic=missing",
                            stream.stream_type, stream.audio_type
                        );
                        error!("Failed to open microphone sink: {err}");
                        return Err(RtspError::Code(HttpStatus::InternalServerError));
                    }
                    Ok(sink) => sink,
                },
            );
            record_codec.replace(codec);
        }

        let receiver = match RtpReceiver::new(
            self.bind_ip,
            self.peer_ip,
            self.stream_encryption,
            &stream,
            codec,
            sink,
            record_codec,
            record_sink,
        ) {
            Ok(v) => v,
            Err(err) => {
                warn!(
                    "iPhone audio SETUP failed: reason=rtp_receiver stream_type={:?} audio_type={:?} input={}",
                    stream.stream_type, stream.audio_type, stream.input
                );
                error!("Failed to start RTP receiver: {err}");
                return Err(RtspError::Code(HttpStatus::InternalServerError));
            }
        };

        debug!("Created RtpReceiver");

        let resp = StreamDescriptionResponse::new_audio(
            stream.stream_type,
            stream.stream_connection_id,
            receiver.local_port_rtp,
            receiver.local_port_rtcp,
            false,
            true,
        );
        audio_stream.replace(receiver);

        info!(
            "iPhone audio SETUP accepted: stream_type={:?} audio_type={:?} audio_format={}:0x{:x} input={} latency_ms={}",
            stream.stream_type,
            stream.audio_type,
            stream.audio_format.debug_label(),
            stream.audio_format.bits(),
            stream.input,
            stream.audio_latency_ms
        );

        Ok(resp)
    }

    async fn setup_stream(&mut self, stream: StreamDescription) -> RtspResult<StreamDescriptionResponse> {
        match stream {
            StreamDescription::Playback(v) => self.setup_playback(v).await,
            StreamDescription::AudioLegacy(v) => self.setup_audio(v.as_modern()).await,
            StreamDescription::Audio(v) => self.setup_audio(v).await,
            StreamDescription::Screen(v) => self.setup_screen(v).await,
            StreamDescription::Invalid => {
                crate::unknown_protocol::record_key("airplay", "stream_description", "invalid");
                Err(RtspError::Code(HttpStatus::NotAcceptable))
            }
        }
    }

    async fn setup_playback(&mut self, playback: StreamDescriptionPlayback) -> RtspResult<StreamDescriptionResponse> {
        info!("iPhone playback SETUP request: stream_type={:?}", playback.stream_type());
        let response = self.sink.open_playback(playback).await?;
        if response.stream_type != StreamType::VideoPlayback || response.stream_id.is_none() {
            return Err(RtspError::ProtocolViolation("invalid playback SETUP response"));
        }
        info!(
            "iPhone playback SETUP accepted: stream_type={:?} stream_id={:?}",
            response.stream_type, response.stream_id
        );
        Ok(response)
    }

    async fn respond_setup_initial(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if self.state != AirPlayReceiverState::InitialSetup {
            return Err(RtspError::ProtocolViolation("initial setup in invalid state"));
        }

        self.stream_encryption = AirPlayStreamEncryption::Unconfigured;

        crate::unknown_protocol::observe_unknown_plist_keys(
            req.payload.as_ref(),
            crate::msg::plist_keys::INITIAL_SETUP_KEYS,
        );
        let data: InitialSetup = req.get_plist()?;
        if !self.pinned_carplay() {
            debug!("Initial Setup: {data:?}");
        }
        if data.features.iter().any(|feature| matches!(feature, ControllerFeature::Invalid)) {
            crate::unknown_protocol::record_key("airplay", "controller_feature", "unknown");
        }

        let pinned = self.pinned_carplay();
        let shared_secret = self.pairing.shared_secret();
        if pinned && shared_secret.is_none() {
            return Err(RtspError::NotEncrypted);
        }
        if let Some(et) = data.et {
            // Fun fact about mirroring: iOS enforces FairPlay, but if you add HomeKit pairing to the mix...
            // ...they suddenly cancel out after initial /fp-setup handshake and /pair-verify
            // and the key for the stream is just the the HomeKit shared secret, like a normal modern CarPlay session :|
            // So you can skip FairPlay key descrambler, but then Apple will add 5s connection penalty before even attempting to connect...
            // which likely is fixable by some better Bonjour meta

            if shared_secret.is_some() {
                return Err(RtspError::ProtocolViolation(
                    "after /pair-verify streams are always encrypted using ChaCha shared secret",
                ));
            }

            if et == AirPlayEncryptionType::NONE {
                self.stream_encryption = AirPlayStreamEncryption::None;
                warn!("Encryption of media streams is disabled");
            } else if let Some(ekey) = data.ekey
                && let Some(eiv) = data.eiv
            {
                let audio_iv: [u8; 16] = eiv
                    .as_ref()
                    .try_into()
                    .map_err(|_| RtspError::ProtocolViolation("expected 16-byte eiv in initial setup"))?;

                match et {
                    AirPlayEncryptionType::MFI_SAPv1 => {
                        // AES key scrambled by /auth-setup MFi session
                        if let Err(err) = self.pairing.decrypt_mfi_sap_key(ekey.as_ref(), &audio_iv) {
                            return Err(RtspError::ProtocolViolationString(format!("failed to decrypt MFi SAP keys: {err}")));
                        }

                        let Some((key, iv)) = self.pairing.aes_keys() else {
                            return Err(RtspError::ProtocolViolation("failed to obtain AES keys after MFi SAP setup"));
                        };
                        info!("Using MFi SAP for media streams encryption");
                        self.stream_encryption = AirPlayStreamEncryption::Aes { key, iv };
                    }
                    AirPlayEncryptionType::FAIRPLAY => {
                        // AES key scrambled by /fp-setup scrambler
                        if let Err(err) = self.pairing.decrypt_fairplay_key(ekey.as_ref(), &audio_iv) {
                            return Err(RtspError::ProtocolViolationString(format!(
                                "Failed to decrypt FAIRPLAY keys: {err}"
                            )));
                        }

                        let Some((key, iv)) = self.pairing.aes_keys() else {
                            return Err(RtspError::ProtocolViolation("failed to obtain AES keys after FAIRPLAY setup"));
                        };
                        self.stream_encryption = AirPlayStreamEncryption::Aes { key, iv };
                        info!("Using FairPlay for media streams encryption");
                    }

                    _ => {}
                }
            }
        }

        if matches!(self.stream_encryption, AirPlayStreamEncryption::Unconfigured)
            && let Some(shared_secret) = shared_secret
        {
            self.stream_encryption = AirPlayStreamEncryption::ChaCha { shared_secret };
            info!("Using HomeKit ChaCha for media streams encryption");
        }

        self.check_pinned_enrollment()?;
        let mut bind_ip = self.bind_ip;
        bind_ip.set_port(0);

        let mut timing_remote = self.peer_ip;
        timing_remote.set_port(data.timing_port);

        let (timing_client, media_clock) = TimingClient::new();
        let (timing_client, timing_bind, _) = UdpHelper::connect(timing_remote, timing_client)?;

        let mut events = None;
        if self.features.contains(AirPlayFeature::CAR) {
            events.replace(self.do_setup_events().await?);
        }
        self.check_pinned_enrollment()?;

        let handle = Arc::new(AirPlayReceiverHandleImpl::new(
            self.streams.event_rtsp.clone(),
            media_clock.clone(),
            self.task_queue_tx.clone(),
            &self.iface,
            self.wireless,
            self.close_pending_tx.clone(),
        ));

        self.sink.init(handle.clone())?;
        self.sink_had_init = true;

        let lock = self.shared.lock(handle.clone());
        if lock.is_none() {
            warn!("Rejected incoming AirPlay connection, because session is already active!");
            return Err(RtspError::Code(HttpStatus::NotEnoughBandwidth));
        }

        self.lock.replace(lock.unwrap());

        self.sink.on_initial_setup().await?;
        self.check_pinned_enrollment()?;

        if self.features.contains(AirPlayFeature::CAR) && self.wireless {
            self.init_iap2(handle.clone()).await;
        }
        self.check_pinned_enrollment()?;

        let (keep_alive_socket, keep_alive_bind) = UdpHelper::bind(bind_ip, KeepAliveServer::new())?;

        // Never enable a feature that the device did not offer
        let mut enabled_features = self.sink.negotiate_features(&data.features).await;
        self.check_pinned_enrollment()?;
        enabled_features.retain(|feature| data.features.contains(feature));
        // Phase 1 (#629): default-off dual gate for viewAreas feature echo.
        if !crate::msg::view_area_declaration_enabled(false) {
            enabled_features.retain(|feature| *feature != ControllerFeature::ViewAreas);
        }
        info!("Enabled controller features: {enabled_features:?}");

        let mut r = InitialSetupResponse {
            event_port: events.unwrap_or(0),
            keep_alive_port: Some(keep_alive_bind.port()),
            streams: None,
            timing_port: timing_bind.port(),
            enabled_features,
        };

        if self.features.contains(AirPlayFeature::CAR) && Self::CARPLAY_FORCE_HEVC {
            r.enabled_features.push(ControllerFeature::Hevc);
        }

        self.streams.keep_alive_socket.replace(keep_alive_socket);
        self.streams.timing_socket.replace(timing_client);
        self.streams.media_clock.replace(media_clock);
        self.streams.handle.replace(handle);

        resp.set_plist(r)?;
        self.state.change(AirPlayReceiverState::PreRecord);
        Ok(())
    }

    async fn do_setup_events(&mut self) -> RtspResult<u16> {
        let secret = self.pairing.shared_secret();
        if self.pinned_carplay() && secret.is_none() {
            return Err(RtspError::NotEncrypted);
        }

        let mut bind_ip = self.bind_ip;
        bind_ip.set_port(0);

        let event_session = match secret {
            Some(shared_secret) => EventsClient::new(shared_secret),
            None => EventsClient::unencrypted(),
        };

        let event_rtsp = event_session.rtsp_client();

        let (event_socket, event_bind) = TcpHelper::accept_timeout(bind_ip, Self::TCP_REVERSE_CONN_TIMEOUT, event_session)?;
        self.streams.event_socket.replace(event_socket);
        self.streams.event_rtsp.replace(event_rtsp);

        Ok(event_bind.port())
    }

    async fn respond_command(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        match Command::deserialize_caching(&req.payload, &mut self.serializer) {
            Err(err) => {
                let status = match &err {
                    CommandError::UnknownCommand(_) => HttpStatus::NotImplemented,
                    CommandError::InvalidPayload(_) => HttpStatus::BadRequest,
                    CommandError::FailedDeserialize(_, _) => HttpStatus::BadRequest,
                };
                match &err {
                    // Already recorded once (with a sanitized key) by Command::deserialize.
                    CommandError::UnknownCommand(_) => {}
                    _ => warn!("Failed to deserialize command: {err:?}"),
                }
                resp.status = status;
                resp.headers.clear();
                resp.payload.clear();
                resp.cseq = req.cseq;
                Ok(())
            }
            Ok(v) => {
                let v = v.with_stream_id(req.get_header(&HttpHeader::XAppleStreamID).map(str::to_owned));
                // Tunnelled iAP2 bytes can contain private metadata.
                if !matches!(v, Command::IApSendMessage(_)) {
                    warn!("Received command: {v:?}");
                }
                let next = self.handle_command(v).await?;
                *resp = next;
                resp.cseq = req.cseq; // User does not have to know the correct CSeq so we have to correct it
                Ok(())
            }
        }
    }

    async fn handle_command(&mut self, cmd: Command) -> RtspResult<RtspResponse> {
        self.sink.on_command_raw(&cmd).await?;

        match cmd {
            Command::ModesChanged(v) => {
                let _old_modes = self.modes;
                self.modes.feed(&v.0);

                // Call on_modes even if modes are unchanged.
                // Looks like iPhone likes asserting modes again in certain situations
                // to be more resilent to racy OEM implementations.
                warn!("Received updated modes: {:?}", self.modes);
                self.sink.on_modes(&self.modes).await;

                Ok(RtspResponse::new(None, HttpStatus::Ok))
            }
            Command::RequestViewArea(request) => {
                // The phone's request is advisory. Only a validated answer moves
                // the picture; an invalid index would be silently clamped to 0.
                if let Some(update) = self.sink.on_view_area_request(&request).await {
                    if let Some(handle) = self.streams.handle.as_ref() {
                        handle.send_command_and_forget(Command::UpdateViewArea(update));
                    }
                }
                Ok(RtspResponse::new(None, HttpStatus::Ok))
            }
            Command::IApSendMessage(cmd) => {
                if let Some(iap2) = self.streams.iap2.as_mut() {
                    iap2.read_frame_buf(&cmd.data);
                } else {
                    warn!("Ignoring incoming iAP2 data because pipe is inactive");
                }

                Ok(RtspResponse::new(None, HttpStatus::Ok))
            }
            _ => Ok(RtspResponse::new(None, HttpStatus::Ok)),
        }
    }

    fn is_idle(&self) -> bool {
        let s = &self.streams;
        s.main_audio.is_none() && s.alt_audio.is_none() && s.screen.is_none() && s.alt_screen.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::carplay_rx::AirPlayReceiverSink;
    use crate::msg::{CommandRequestViewArea, CommandUpdateViewArea};
    use async_trait::async_trait;
    use bytes::BytesMut;
    use catplay_hap::HomekitStorageFile;

    struct NullSink;

    impl AsyncShutdown for NullSink {}
    impl EventSleeper for NullSink {}
    impl EventReconciler for NullSink {
        type Error = RtspError;
    }

    #[async_trait]
    impl AirPlayReceiverSink for NullSink {}

    fn carplay_receiver() -> AirPlayReceiver {
        AirPlayReceiver::new(
            "fake_iface",
            MacAddr6::default(),
            HomekitStorageFile::memory(),
            None,
            AirPlayServerShared::new(),
            Box::new(NullSink),
            AirPlayReceiverProfile::CarPlay,
        )
    }

    async fn send(receiver: &mut AirPlayReceiver, req: RtspRequest) -> (RtspResult<()>, HttpStatus) {
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        let result = receiver.process_request(&req, &mut resp).await;
        (result, resp.status)
    }

    #[tokio::test]
    async fn pinned_carplay_preserves_discovery_but_denies_unverified_setup() {
        let receiver = carplay_receiver();
        let id = uuid::Uuid::from_bytes([1; 16]);
        let key = [2; 32];
        receiver.homekit.add_paired(id, key).unwrap();
        let mut receiver = receiver.with_pinned_carplay_controller(id, key).unwrap();
        assert!(receiver.strict_control());
        assert!(receiver.features.contains(AirPlayFeature::CAR));
        assert_eq!(send(&mut receiver, RtspRequest::new(Get, "/info")).await.0, Ok(()));
        for (method, url) in [(Setup, "rtsp://fixture"), (Record, "rtsp://fixture"),
            (Post, "/command"), (Post, "/pair-setup"), (Post, "/auth-setup"), (Post, "/fp-setup")] {
            assert_eq!(send(&mut receiver, RtspRequest::new(method, url)).await.0, Err(RtspError::NotEncrypted));
        }
        assert!(!receiver.sink_had_init);
        assert!(receiver.lock.is_none());
    }

    fn controller_key(store: &dyn HomekitStorage) -> [u8;32] {
        let hex = store.public_key_as_hex();
        std::array::from_fn(|i| u8::from_str_radix(&hex[i*2..i*2+2],16).unwrap())
    }

    async fn verify_pinned(receiver: &mut AirPlayReceiver, controller: &dyn HomekitStorage) {
        use catplay_hap::pair_verify::PairVerify;
        let (client,m1)=PairVerify::client().unwrap();
        let req=RtspRequest::post("/pair-verify",BytesMut::from(m1.as_slice()));
        let mut resp=RtspResponse::new(None,HttpStatus::Ok);
        let result=receiver.on_event(RtspReceiverEvent::Request{request:&req,response:&mut resp}).await;
        assert!(result.encrypt_after_response.is_none());
        let (_,m3)=client.handle(controller,&resp.payload).unwrap();
        let req=RtspRequest::post("/pair-verify",BytesMut::from(m3.as_slice()));
        let mut resp=RtspResponse::new(None,HttpStatus::Ok);
        let result=receiver.on_event(RtspReceiverEvent::Request{request:&req,response:&mut resp}).await;
        assert!(result.encrypt_after_response.is_some());
    }

    #[tokio::test]
    async fn pinned_carplay_reservation_is_scoped_and_revocation_closes_idle_session() {
        let mut a=carplay_receiver();
        let mut b=carplay_receiver();
        let mut other=carplay_receiver();
        b.shared=a.shared.clone();
        b.homekit=a.homekit.clone();
        let controller=HomekitStorageFile::memory();
        let id=controller.device_id();
        let key=controller_key(&*controller);
        a.homekit.add_paired(id,key).unwrap();
        controller.add_paired(a.homekit.device_id(),controller_key(&*a.homekit)).unwrap();
        other.homekit.add_paired(id,key).unwrap();
        controller.add_paired(other.homekit.device_id(),controller_key(&*other.homekit)).unwrap();
        a=a.with_pinned_carplay_controller(id,key).unwrap();
        b=b.with_pinned_carplay_controller(id,key).unwrap();
        other=other.with_pinned_carplay_controller(id,key).unwrap();
        verify_pinned(&mut a,&*controller).await;
        verify_pinned(&mut b,&*controller).await;
        verify_pinned(&mut other,&*controller).await;
        a.reserve_initial_setup().unwrap();
        assert_eq!(b.reserve_initial_setup(),Err(HttpStatus::NotEnoughBandwidth.into()));
        assert!(other.reserve_initial_setup().is_ok());
        assert!(!b.sink_had_init);
        // No polling: a pending sleep must stay idle until the relevant
        // store changes, then wake even if the original key is restored.
        assert!(tokio::time::timeout(Duration::from_millis(10), a.enrollment_check.sleep()).await.is_err());
        a.homekit.add_paired(id,[7;32]).unwrap();
        a.homekit.add_paired(id,key).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), a.enrollment_check.sleep()).await.unwrap().is_some());
        assert!(a.reconcile_close_status().await.is_err());
        assert!(matches!(a.state,AirPlayReceiverState::Closed(_)));
        assert!(other.reconcile_close_status().await.is_ok());
        assert!(a.shared.lock_restricted().is_none());
        drop(a);
        assert!(b.shared.lock_restricted().is_some());
    }

    #[test]
    fn pinned_carplay_rejects_stale_snapshot() {
        let receiver = carplay_receiver();
        let id = uuid::Uuid::from_bytes([1; 16]);
        receiver.homekit.add_paired(id, [3; 32]).unwrap();
        assert!(receiver.with_pinned_carplay_controller(id, [2; 32]).is_err());
    }

    #[tokio::test]
    async fn unpaired_get_info_stays_available_for_discovery() {
        let mut receiver = carplay_receiver();
        let (result, status) = send(&mut receiver, RtspRequest::new(RtspMethod::Get, "/info")).await;
        assert_eq!(result, Ok(()));
        assert_eq!(status, HttpStatus::Ok);
    }

    #[tokio::test]
    async fn unpaired_post_info_stays_available_for_discovery() {
        let mut receiver = carplay_receiver();
        let (result, status) = send(&mut receiver, RtspRequest::post("/info", BytesMut::new())).await;
        assert_eq!(result, Ok(()));
        assert_eq!(status, HttpStatus::Ok);
    }

    #[tokio::test]
    async fn unpaired_post_command_is_rejected_with_not_encrypted() {
        let mut receiver = carplay_receiver();
        let (result, _) = send(&mut receiver, RtspRequest::post("/command", BytesMut::new())).await;
        assert_eq!(result, Err(RtspError::NotEncrypted));
        assert_eq!(RtspError::NotEncrypted.to_code(), HttpStatus::Forbidden);
    }

    struct ViewAreaSink;

    impl AsyncShutdown for ViewAreaSink {}
    impl EventSleeper for ViewAreaSink {}
    impl EventReconciler for ViewAreaSink {
        type Error = RtspError;
    }

    #[async_trait]
    impl AirPlayReceiverSink for ViewAreaSink {
        async fn on_info(&mut self, info: &mut InfoMessageResponse) {
            use crate::msg::{Display, DisplayFeature, SafeArea, ViewArea};
            info.displays.push(Display {
                uuid: "main".into(),
                features: DisplayFeature::default(),
                width_pixels: 1920,
                height_pixels: 720,
                width_physical: 292,
                height_physical: 110,
                initial_view_area: Some(0),
                adjacent_view_areas: Some(vec![1]),
                view_areas: Some(vec![
                    ViewArea {
                        origin_x_pixels: 0,
                        origin_y_pixels: 0,
                        width_pixels: 1920,
                        height_pixels: 720,
                        safe_area: Some(SafeArea { origin_x_pixels: 0, origin_y_pixels: 0, width_pixels: 1920, height_pixels: 720 }),
                        view_area_status_bar_edge: Some(0),
                        view_area_transition_control: None,
                    },
                    ViewArea {
                        origin_x_pixels: 0,
                        origin_y_pixels: 0,
                        width_pixels: 1200,
                        height_pixels: 720,
                        safe_area: Some(SafeArea { origin_x_pixels: 0, origin_y_pixels: 0, width_pixels: 1200, height_pixels: 720 }),
                        view_area_status_bar_edge: Some(2),
                        view_area_transition_control: None,
                    },
                ]),
                view_area_transition_control: Some(catplay_plist::FlexBool::from(true)),
                ..Default::default()
            });
        }
    }

    fn carplay_receiver_with_sink(sink: Box<dyn AirPlayReceiverSink>) -> AirPlayReceiver {
        AirPlayReceiver::new(
            "fake_iface",
            MacAddr6::default(),
            HomekitStorageFile::memory(),
            None,
            AirPlayServerShared::new(),
            sink,
            AirPlayReceiverProfile::CarPlay,
        )
    }

    #[tokio::test]
    async fn info_strips_view_area_declaration_when_gate_is_off() {
        // Ensure env gate is off for this test.
        // SAFETY: test-only env mutation; no other test sets these vars.
        unsafe {
            std::env::remove_var(crate::msg::VIEW_AREA_DECLARATION_ENV);
            std::env::remove_var(crate::msg::VIEW_AREA_DECLARATION_OPT_IN_ENV);
        }

        let mut receiver = carplay_receiver_with_sink(Box::new(ViewAreaSink));
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        let result = receiver.process_request(&RtspRequest::new(RtspMethod::Get, "/info"), &mut resp).await;
        assert_eq!(result, Ok(()));
        assert_eq!(resp.status, HttpStatus::Ok);

        let body = resp.payload.to_vec();
        let info: InfoMessageResponse = catplay_plist::from_bytes(&body).unwrap();
        assert_eq!(info.displays.len(), 1);
        let d = &info.displays[0];
        assert!(d.view_areas.is_none(), "viewAreas must not be advertised when gate is off");
        assert!(d.initial_view_area.is_none());
        assert!(d.adjacent_view_areas.is_none());
        assert!(d.view_area_transition_control.is_none());
    }


    struct RequestingSink {
        answered: std::sync::Arc<std::sync::Mutex<Option<CommandUpdateViewArea>>>,
    }

    impl AsyncShutdown for RequestingSink {}
    impl EventSleeper for RequestingSink {}
    impl EventReconciler for RequestingSink {
        type Error = RtspError;
    }

    #[async_trait]
    impl AirPlayReceiverSink for RequestingSink {
        async fn on_view_area_request(&mut self, request: &CommandRequestViewArea) -> Option<CommandUpdateViewArea> {
            let answer = CommandUpdateViewArea {
                uuid: request.uuid.clone(),
                view_area_index: request.view_area_index,
                animation_duration_millis: 3000,
                adjacent_view_areas: Some(vec![0]),
            };
            *self.answered.lock().unwrap() = Some(answer.clone());
            Some(answer)
        }
    }

    #[tokio::test]
    async fn request_view_area_reaches_sink_and_is_answered() {
        use crate::msg::{Command, CommandRequestViewArea};
        let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mut receiver = carplay_receiver_with_sink(Box::new(RequestingSink { answered: answered.clone() }));
        receiver.pairing.state = PairingStateRx::Encrypted { key: [0; 32] };
        let payload = Command::RequestViewArea(CommandRequestViewArea {
            uuid: "main".into(),
            view_area_index: 1,
        })
        .serialize()
        .unwrap();
        let (result, status) = send(
            &mut receiver,
            RtspRequest::post("/command", BytesMut::from(&payload[..])),
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(status, HttpStatus::Ok);
        let answer = answered.lock().unwrap().clone().expect("sink answer");
        assert_eq!(answer.view_area_index, 1);
        assert_eq!(answer.uuid, "main");
    }

    #[tokio::test]
    async fn paired_post_command_reaches_handler() {
        let mut receiver = carplay_receiver();
        receiver.pairing.state = PairingStateRx::Encrypted { key: [0; 32] };
        // An empty payload is not a valid command, so the handler itself answers 400.
        let (result, status) = send(&mut receiver, RtspRequest::post("/command", BytesMut::new())).await;
        assert_eq!(result, Ok(()));
        assert_eq!(status, HttpStatus::BadRequest);
    }
}
