//! Real manager reconciliation with a synthetic head unit and verified
//! source. Never poll the real BlueZ overlay policy or bind off loopback.
use super::*;
use crate::{
    airplay::{AuthorityPublisher, Eligibility, SessionConfig},
    airplay_owner_port::MirrorAdmission,
};
use async_trait::async_trait;
use bytes::BytesMut;
use catplay_carplay::{
    carplay_rx::{
        AirPlayReceiverProfile, AirPlayReceiverSink,
        sink::{AirPlayReceiver, AirPlayServerShared, VerifiedAudioOffer},
    },
    carplay_tx::{AirPlayRtspClient, AirPlayTransmitterBootstrapStreams, AirPlayTransmitterImpl, AirPlayTransmitterProxy},
    cipher::AirPlayStreamEncryption,
    clock::{RtcpTimeSyncPacket, TimingServer},
    events::CommandQueue,
    modes::{ResourceConstraint, ResourceManager, ResourceState},
    msg::{
        AudioFormat, AudioType, ControllerFeature, Display, InitialSetup, Setup, SetupResponse, StreamDescription,
        StreamDescriptionAudio, StreamDescriptionPlayback, StreamDescriptionResponse, StreamDescriptionScreen, StreamType,
        TeardownPayload,
    },
    rtsp_frame::{RtspMethod, RtspRequest},
    rtsp_session::{
        RtspReceiver, RtspReceiverCallback, RtspReceiverEvent, RtspReceiverEventResult, RtspTransmitter, RtspTransmitterCallback,
        RtspTransmitterEvent,
    },
};
use catplay_hap::{HomekitStorage, HomekitStorageFile, pair_verify::PairVerify};
use catplay_plist::{Dictionary, Value};
use catplay_tokio::TcpHelper;
use catplay_util::{AsyncShutdown, EventReconciler, EventSink, EventSleeper};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc as tmpsc, oneshot as toneshot},
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(2);
struct NoSink;
impl AsyncShutdown for NoSink {}
impl EventSleeper for NoSink {}
impl EventReconciler for NoSink {
    type Error = RtspError;
}
impl AirPlayReceiverSink for NoSink {
    fn init(&mut self, _: AirPlayReceiverHandleRef) -> RtspResult<()> {
        panic!("legacy sink must not initialize")
    }
}
struct ClientInit(Option<toneshot::Sender<AirPlayRtspClient>>);
impl AsyncShutdown for ClientInit {}
impl EventSleeper for ClientInit {}
impl EventReconciler for ClientInit {
    type Error = RtspError;
}
#[async_trait]
impl EventSink<RtspTransmitterEvent, ()> for ClientInit {
    async fn on_event<'a>(&mut self, e: RtspTransmitterEvent) {
        if let RtspTransmitterEvent::Init { queue, handle } = e {
            let _ = self
                .0
                .take()
                .unwrap()
                .send(AirPlayRtspClient::new(queue, handle, HomekitStorageFile::memory(), None).with_timeout(LIMIT));
        }
    }
}
impl RtspTransmitterCallback for ClientInit {}
struct CarRequest {
    method: RtspMethod,
    url: String,
    command: Option<Command>,
    setup: Option<Setup>,
    teardown: Option<TeardownPayload>,
    reply: toneshot::Sender<Option<SetupResponse>>,
}
struct MockCar(tmpsc::Sender<CarRequest>);
impl AsyncShutdown for MockCar {}
impl EventSleeper for MockCar {}
impl EventReconciler for MockCar {
    type Error = RtspError;
}
#[async_trait]
impl EventSink<RtspReceiverEvent<'_>, RtspReceiverEventResult> for MockCar {
    async fn on_event<'a>(&mut self, e: RtspReceiverEvent<'a>) -> RtspReceiverEventResult {
        if let RtspReceiverEvent::Request { request, response } = e {
            let (reply, answer) = toneshot::channel();
            let command = if request.method == RtspMethod::Post && request.url == "/command" {
                Command::deserialize(&request.payload).ok()
            } else {
                None
            };
            self.0
                .send(CarRequest {
                    method: request.method,
                    url: request.url.to_string(),
                    command,
                    setup: if request.method == RtspMethod::Setup {
                        Some(request.get_plist().unwrap())
                    } else {
                        None
                    },
                    teardown: if request.method == RtspMethod::Teardown {
                        Some(request.get_plist().unwrap())
                    } else {
                        None
                    },
                    reply,
                })
                .await
                .unwrap();
            if let Ok(Some(body)) = answer.await {
                response.set_plist(body).unwrap();
            }
        }
        RtspReceiverEventResult::ready()
    }
}
impl RtspReceiverCallback for MockCar {}

struct Fixture {
    manager: CarManager,
    requests: tmpsc::Receiver<CarRequest>,
    _car: TcpHelper<RtspReceiver<MockCar>>,
    _client: TcpHelper<RtspTransmitter<ClientInit>>,
    _command_queue: CommandQueue,
    _proxy_ops: mpsc::UnboundedSender<TxAdapterOp>,
}
async fn fixture() -> Fixture {
    let (requests, rx) = tmpsc::channel(4);
    let (car, addr) = TcpHelper::accept_once("127.0.0.1:0", RtspReceiver::new(MockCar(requests))).unwrap();
    let (init, ready) = toneshot::channel();
    let control = TcpHelper::connect_timeout(addr, LIMIT, RtspTransmitter::new(ClientInit(Some(init)))).unwrap();
    let client = timeout(LIMIT, ready).await.unwrap().unwrap();
    let (_, clock) = TimingServer::new();
    let (command_queue, drain) = CommandQueue::new();
    let tx = AirPlayTransmitterImpl::new(AirPlayTransmitterBootstrapStreams {
        peer_ip: addr,
        bind_ip: "127.0.0.1:0".parse().unwrap(),
        client: Some(client),
        info: Some(InfoMessageResponse {
            displays: vec![Display {
                uuid: "fixture".into(),
                width_pixels: 800,
                height_pixels: 480,
                ..Default::default()
            }],
            ..Default::default()
        }),
        media_clock: Some(clock),
        cipher: AirPlayStreamEncryption::ChaCha { shared_secret: [7; 32] },
        cmd_drain: Some(drain),
        enabled_features: vec![ControllerFeature::VideoPlayback],
        ..Default::default()
    });
    let (ops, proxy_rx) = mpsc::unbounded();
    let mut manager = CarManager::new(
        TeardownGuard::noop(AirPlayTransmitterProxy::new(tx)),
        proxy_rx,
        None,
        "offline-fixture".into(),
    )
    .await
    .unwrap();
    // Explicit synthetic post-RECORD car state. No normal stream yet;
    // exercise the same drain/SETUP/restore transaction used at runtime.
    manager.car_had_record = true;
    manager.initial_screen_steal_attempted = true;
    manager.modes.modes_mut().screen = ResourceManager::new(
        ResourceState::ControllerHas,
        ResourceConstraint::Anytime,
        ResourceConstraint::Anytime,
    );
    manager.modes.clear_dirty();
    Fixture {
        manager,
        requests: rx,
        _car: car,
        _client: control,
        _command_queue: command_queue,
        _proxy_ops: ops,
    }
}

fn public_key(s: &dyn HomekitStorage) -> [u8; 32] {
    let hex = s.public_key_as_hex();
    std::array::from_fn(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
}
struct Source {
    _receiver: AirPlayReceiver,
    phone: TcpStream,
    _timing: catplay_util::AbortOnDropHandle<()>,
    origin: Instant,
    _audio: Option<(UdpSocket, UdpSocket)>,
}
async fn source() -> (Source, MirrorAdmission, AuthorityPublisher) {
    let (source, admission, publisher, _) = source_impl(false).await;
    (source, admission, publisher)
}
async fn source_impl(
    with_audio: bool,
) -> (
    Source,
    MirrorAdmission,
    AuthorityPublisher,
    Option<oneshot::Receiver<AudioAnchorRequest>>,
) {
    let server = HomekitStorageFile::memory();
    let client = HomekitStorageFile::memory();
    server
        .add_paired(client.device_id(), public_key(&*client))
        .unwrap();
    client
        .add_paired(server.device_id(), public_key(&*server))
        .unwrap();
    let (offer, rx) = toneshot::channel();
    let mut receiver = AirPlayReceiver::new(
        "lo",
        "02:00:00:00:00:01".parse().unwrap(),
        server,
        None,
        AirPlayServerShared::new(),
        Box::new(NoSink),
        AirPlayReceiverProfile::AppleTV,
    )
    .with_verified_mirror_offer(client.device_id(), offer)
    .unwrap();
    let (audio_offer, audio_rx) = toneshot::channel::<VerifiedAudioOffer>();
    if with_audio {
        receiver = receiver.with_verified_audio_offer(audio_offer).unwrap();
    }
    receiver.bind_ip = "127.0.0.1:123".parse().unwrap();
    receiver.peer_ip = "127.0.0.1:456".parse().unwrap();
    let (step, m1) = PairVerify::client().unwrap();
    let mut resp = RtspResponse::new(None, HttpStatus::Ok);
    let req = RtspRequest::post("/pair-verify", BytesMut::from(m1.as_slice()));
    assert!(
        receiver
            .on_event(RtspReceiverEvent::Request {
                request: &req,
                response: &mut resp
            })
            .await
            .response
            .is_none()
    );
    let (_, m3) = step.handle(&*client, &resp.payload).unwrap();
    let req = RtspRequest::post("/pair-verify", BytesMut::from(m3.as_slice()));
    assert!(
        receiver
            .on_event(RtspReceiverEvent::Request {
                request: &req,
                response: &mut resp
            })
            .await
            .encrypt_after_response
            .is_some()
    );
    let timing = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let timing_port = timing.local_addr().unwrap().port();
    let origin = Instant::now();
    let timing_task = spawn(async move {
        let mut packet = [0; 64];
        loop {
            let (n, peer) = timing.recv_from(&mut packet).await.unwrap();
            let req = RtcpTimeSyncPacket::parse(&packet[..n]).unwrap();
            let stamp = NtpU64::from_monotonic_nanos(origin.elapsed().as_nanos() as i128 + 2_208_988_800i128 * 1_000_000_000);
            let response = RtcpTimeSyncPacket::build_response(req.t3, stamp, stamp);
            timing.send_to(&response.serialize(), peer).await.unwrap();
        }
    });
    let req = RtspRequest::with_plist(
        RtspMethod::Setup,
        "rtsp://fixture",
        InitialSetup {
            device_id: "fixture".into(),
            model: "fixture".into(),
            name: "fixture".into(),
            os_build_version: "fixture".into(),
            session_uuid: "00000000-0000-0000-0000-000000000001".into(),
            source_version: "fixture".into(),
            timing_port,
            is_screen_mirroring_session: true,
            ..Default::default()
        },
    )
    .unwrap();
    receiver.process_request(&req, &mut resp).await.unwrap();
    let req = RtspRequest::with_plist(
        RtspMethod::Setup,
        "rtsp://fixture",
        Setup::new(&[StreamDescriptionScreen::new(7, StreamType::Screen, Duration::from_millis(75), "fixture").into()]),
    )
    .unwrap();
    receiver.process_request(&req, &mut resp).await.unwrap();
    let setup: SetupResponse = resp.get_plist().unwrap();
    let phone = TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
        .await
        .unwrap();
    let transport = timeout(LIMIT, rx)
        .await
        .unwrap()
        .unwrap()
        .accept()
        .await
        .unwrap();
    let (audio, phone_audio, anchor_rx) = if with_audio {
        let data = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ctrl = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let desc = StreamDescriptionAudio::new(
            8,
            Duration::from_millis(75),
            StreamType::MainAudio,
            AudioFormat::PCM_48000_STEREO,
            AudioType::Media,
            Some(data.local_addr().unwrap().port()),
            Some(ctrl.local_addr().unwrap().port()),
            false,
            false,
            false,
        );
        let req = RtspRequest::with_plist(RtspMethod::Setup, "rtsp://fixture", Setup::new(&[desc.into()])).unwrap();
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        data.connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let audio = timeout(LIMIT, audio_rx)
            .await
            .unwrap()
            .unwrap()
            .accept()
            .unwrap();
        timeout(LIMIT, async {
            while audio
                .map_source_timestamp(NtpU64::from_monotonic_nanos(origin.elapsed().as_nanos() as i128))
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture timing synchronization");
        let (anchor_request, anchor_rx) = oneshot::channel();
        (
            Some(MirrorAudioAdmission {
                transport: audio,
                anchor_request,
            }),
            Some((data, ctrl)),
            Some(anchor_rx),
        )
    } else {
        (None, None, None)
    };
    let now = Instant::now();
    let (publisher, authority) = AuthorityPublisher::new(
        Authority {
            epoch: 1,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        },
        now,
    )
    .unwrap();
    (
        Source {
            _receiver: receiver,
            phone,
            _timing: timing_task,
            origin,
            _audio: phone_audio,
        },
        MirrorAdmission {
            transport,
            authority,
            config: SessionConfig::default(),
            capabilities: H264Capabilities {
                max_width: 800,
                max_height: 480,
                max_level: 42,
                baseline: true,
                main: true,
                high: true,
            },
            latency: Duration::from_millis(75),
            audio,
        },
        publisher,
        anchor_rx,
    )
}

// Drive the actual manager's reconciliation and serialized queue, but
// do not call sleep() on the overlay policy: it may register real BlueZ
// agents. Poll the identical transaction wake sources only.
async fn tick(m: &mut CarManager) {
    m.reconcile().await.unwrap();
    if m.tx_idle()
        && let Some(task) = m.tx_queue.pop_front()
    {
        m.tx_current.replace(LazyAsync::new(move || task));
    }
    let _ = m.tx_current.sleep().now_or_never();
    let _ = m.pending_screen_setup.sleep().now_or_never();
    let _ = m.pending_mirror_drain.sleep().now_or_never();
    let _ = m.pending_phone_drain.sleep().now_or_never();
    let _ = m.alt_screen.sleep().now_or_never();
    let _ = m.pending_mirror_setup.sleep().now_or_never();
    let _ = m.pending_audio_anchors.sleep().now_or_never();
    let _ = m.pending_mirror_cleanup.sleep().now_or_never();
    let _ = m.mirror_requests.sleep().now_or_never();
    tokio::task::yield_now().await;
}
async fn drive(m: &mut CarManager, done: impl Fn(&mut CarManager) -> bool) {
    timeout(LIMIT, async {
        while !done(m) {
            tick(m).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("manager transaction deadline");
}
async fn car_request(f: &mut Fixture, method: RtspMethod) -> CarRequest {
    timeout(LIMIT, async {
        loop {
            tick(&mut f.manager).await;
            if let Ok(req) = f.requests.try_recv() {
                assert_eq!(req.method, method);
                return req;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("car request deadline")
}
/// Like `car_request`, but transparently participates in expected ModesChanged
/// posts the manager emits around peer transitions.
async fn car_request_skipping_modes(f: &mut Fixture, method: RtspMethod) -> CarRequest {
    timeout(LIMIT, async {
        loop {
            tick(&mut f.manager).await;
            if let Ok(request) = f.requests.try_recv() {
                if request.method == method {
                    return request;
                }
                if request.method == RtspMethod::Post
                    && matches!(&request.command, Some(Command::ModesChanged(_)))
                {
                    request.reply.send(None).unwrap();
                    continue;
                }
                panic!("unexpected car request {:?} {:?}", request.method, request.command);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("car request deadline")
}

async fn admit(f: &mut Fixture, admission: MirrorAdmission) -> MirrorOwnerPort {
    let mut port = f.manager.attach_airplay_owner().unwrap();
    let mut reply = port.try_admit(admission).unwrap();
    // Start before reconcile schedules a normal overlay SETUP.
    timeout(LIMIT, f.manager.mirror_requests.sleep())
        .await
        .unwrap();
    f.manager.reconcile_airplay_owner();
    assert_eq!(timeout(LIMIT, &mut reply).await.unwrap().unwrap(), Ok(()));
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::DrainingNormal);
    port
}
async fn respond_setup(req: CarRequest) -> TcpListener {
    let setup = req.setup.unwrap();
    let [StreamDescription::Screen(screen)] = setup.streams.as_slice() else {
        panic!("expected screen")
    };
    assert_ne!(screen.stream_connection_id, 0);
    assert_eq!(screen.uuid.as_deref(), Some("fixture"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    req.reply
        .send(Some(SetupResponse {
            streams: vec![StreamDescriptionResponse::new_screen(
                StreamType::Screen,
                listener.local_addr().unwrap().port(),
            )],
        }))
        .unwrap();
    listener
}
async fn finish_cleanup(f: &mut Fixture, port: &mut MirrorOwnerPort) {
    let req = car_request(f, RtspMethod::Teardown).await;
    assert_eq!(req.teardown.as_ref().unwrap().streams[0].stream_type, StreamType::Screen);
    assert!(f.manager.acknowledge_airplay_restored(1).is_err());
    req.reply.send(None).unwrap();
    drive(&mut f.manager, |m| m.mirror_cleanup_ack == Some(1)).await;
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::RestoreRequired);
    assert!(!f.manager.overlay.normal_screen_allowed());
    let reply = port.try_restored(1).unwrap();
    timeout(LIMIT, f.manager.mirror_requests.sleep())
        .await
        .unwrap();
    f.manager.reconcile_airplay_owner();
    assert_eq!(timeout(LIMIT, reply).await.unwrap().unwrap(), Ok(()));
    assert!(f.manager.overlay.normal_screen_allowed());
}
#[tokio::test]
async fn negotiated_manager_transaction_revokes_and_requires_restore_ack() {
    let mut f = fixture().await;
    let (mut source, admission, mut publisher) = source().await;
    let mut port = admit(&mut f, admission).await;
    let req = car_request(&mut f, RtspMethod::Setup).await;
    let listener = respond_setup(req).await;
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::Mirroring).await;
    let (mut car_screen, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    publisher.revoke();
    finish_cleanup(&mut f, &mut port).await;
    use tokio::io::AsyncReadExt;
    assert_eq!(
        timeout(LIMIT, car_screen.read(&mut [0; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        timeout(LIMIT, source.phone.read(&mut [0; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}
#[tokio::test]
async fn manager_revocation_during_setup_never_installs_late_transport() {
    let mut f = fixture().await;
    let (_source, admission, mut publisher) = source().await;
    let mut port = admit(&mut f, admission).await;
    let req = car_request(&mut f, RtspMethod::Setup).await;
    publisher.revoke();
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::RestoreRequired).await;
    let _listener = respond_setup(req).await;
    finish_cleanup(&mut f, &mut port).await;
}

#[tokio::test]
async fn manager_phone_arrival_cancels_queued_setup_before_dispatch() {
    let mut f = fixture().await;
    let (_source, admission, _publisher) = source().await;
    let mut port = admit(&mut f, admission).await;
    // Complete the normal drain task without dispatching the next task.
    let drain = f.manager.tx_queue.pop_front().unwrap();
    timeout(LIMIT, drain).await.unwrap().unwrap();
    timeout(LIMIT, f.manager.pending_mirror_drain.sleep())
        .await
        .unwrap();
    f.manager.reconcile().await.unwrap();
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::AwaitingMirror);
    assert!(f.manager.pending_mirror_setup.is_some());
    assert_eq!(f.manager.tx_queue.len(), 1);
    let (_, clock) = TimingServer::new();
    let (tasks, _tasks_rx) = mpsc::unbounded();
    let (close, _close_rx) = mpsc::channel(1);
    let handle = std::sync::Arc::new(catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
        None, clock, tasks, "lo", false, close,
    ));
    f.manager.on_peer_connected(handle);
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::RestoreRequired);
    drive(&mut f.manager, |m| m.mirror_cleanup_ack == Some(1)).await;
    assert!(f.manager.iphone_peer.is_some());
    assert!(f.requests.try_recv().is_err(), "no setup or teardown may reach the car");
    assert!(!f.manager.overlay.normal_screen_allowed());
    let reply = port.try_restored(1).unwrap();
    timeout(LIMIT, f.manager.mirror_requests.sleep())
        .await
        .unwrap();
    f.manager.reconcile_airplay_owner();
    assert_eq!(timeout(LIMIT, reply).await.unwrap().unwrap(), Ok(()));
    assert!(f.manager.overlay.normal_screen_allowed());
}

/// Start a real normal screen through the manager's normal SETUP path.
async fn normal_screen(f: &mut Fixture) -> TcpStream {
    let modes = car_request(f, RtspMethod::Post).await;
    modes.reply.send(None).unwrap();
    let request = car_request(f, RtspMethod::Setup).await;
    let listener = respond_setup(request).await;
    let (screen, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    drive(&mut f.manager, |m| {
        m.overlay.has_car_peer() && m.pending_screen_setup.is_none() && m.tx_idle() && m.tx_queue.is_empty()
    })
    .await;
    assert!(f.manager.overlay.normal_screen_allowed());
    screen
}
async fn expect_screen_eof(screen: &mut TcpStream) {
    use tokio::io::AsyncReadExt;
    // A normal session can have an already-written keepalive. Bound the
    // discarded bytes and require EOF before acknowledging TEARDOWN.
    timeout(LIMIT, async {
        let mut total = 0;
        let mut buf = [0; 4096];
        loop {
            let n = screen.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
            assert!(total <= 64 * 1024, "unexpected screen payload");
        }
    })
    .await
    .expect("old screen socket must close");
}
#[tokio::test]
async fn manager_drains_existing_normal_screen_before_mirror_and_restores_after_ack() {
    let mut f = fixture().await;
    let mut normal = normal_screen(&mut f).await;
    let (mut source, admission, mut publisher) = source().await;
    let mut port = f.manager.attach_airplay_owner().unwrap();
    let reply = port.try_admit(admission).unwrap();
    // Unlike empty-screen fixtures, ordinary reconcile dispatches
    // admission naturally with an existing normal peer.
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::DrainingNormal).await;
    assert_eq!(timeout(LIMIT, reply).await.unwrap().unwrap(), Ok(()));
    assert!(!f.manager.overlay.has_car_peer());
    let drain = car_request(&mut f, RtspMethod::Teardown).await;
    assert_eq!(drain.teardown.as_ref().unwrap().streams[0].stream_type, StreamType::Screen);
    expect_screen_eof(&mut normal).await;
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::DrainingNormal);
    assert!(f.manager.pending_mirror_setup.is_none());
    assert!(
        f.requests.try_recv().is_err(),
        "mirror SETUP must wait for normal teardown acknowledgement"
    );
    drain.reply.send(None).unwrap();
    let req = car_request(&mut f, RtspMethod::Setup).await;
    let listener = respond_setup(req).await;
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::Mirroring).await;
    let (mut mirror, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    publisher.revoke();
    finish_cleanup(&mut f, &mut port).await;
    expect_screen_eof(&mut mirror).await;
    expect_screen_eof(&mut source.phone).await;
    assert!(f.requests.try_recv().is_err());
    let _restored_normal = normal_screen(&mut f).await;
}

#[tokio::test]
async fn manager_revocation_during_normal_teardown_blocks_mirror_setup() {
    let mut f = fixture().await;
    let mut normal = normal_screen(&mut f).await;
    let (mut source, admission, mut publisher) = source().await;
    let mut port = f.manager.attach_airplay_owner().unwrap();
    let reply = port.try_admit(admission).unwrap();
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::DrainingNormal).await;
    assert_eq!(timeout(LIMIT, reply).await.unwrap().unwrap(), Ok(()));
    let drain = car_request(&mut f, RtspMethod::Teardown).await;
    expect_screen_eof(&mut normal).await;

    publisher.revoke();
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::RestoreRequired).await;
    assert!(f.manager.pending_mirror_drain.is_some());
    assert!(f.manager.pending_mirror_setup.is_none());
    assert!(f.manager.acknowledge_airplay_restored(1).is_err());
    expect_screen_eof(&mut source.phone).await;

    drain.reply.send(None).unwrap();
    drive(&mut f.manager, |m| m.mirror_cleanup_ack == Some(1)).await;
    assert!(f.requests.try_recv().is_err(), "revoked mirror must never issue SETUP");
    assert!(!f.manager.overlay.normal_screen_allowed());
    assert!(f.manager.acknowledge_airplay_restored(2).is_err());
    let reply = port.try_restored(1).unwrap();
    timeout(LIMIT, f.manager.mirror_requests.sleep())
        .await
        .unwrap();
    f.manager.reconcile_airplay_owner();
    assert_eq!(timeout(LIMIT, reply).await.unwrap().unwrap(), Ok(()));
    assert!(f.manager.overlay.normal_screen_allowed());
    let _restored_normal = normal_screen(&mut f).await;
}

/// Complete real combined SETUP, but do not supply timing evidence.
async fn await_audio_anchor(
    f: &mut Fixture,
    admission: MirrorAdmission,
    mut request: oneshot::Receiver<AudioAnchorRequest>,
) -> (MirrorOwnerPort, AudioAnchorRequest, TcpStream, UdpSocket, UdpSocket) {
    let port = admit(f, admission).await;
    assert!((&mut request).now_or_never().is_none(), "request cannot precede SETUP");
    // The futures oneshot receiver must remain alive (poll by reference).
    let screen_req = car_request(f, RtspMethod::Setup).await;
    let listener = respond_setup(screen_req).await;
    let audio_req = car_request(f, RtspMethod::Setup).await;
    let setup = audio_req.setup.unwrap();
    let [StreamDescription::Audio(audio)] = setup.streams.as_slice() else {
        panic!("expected audio")
    };
    let data = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ctrl = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut metadata = StreamDescriptionResponse::new_audio(
        StreamType::MainAudio,
        audio.stream_connection_id,
        data.local_addr().unwrap().port(),
        ctrl.local_addr().unwrap().port(),
        false,
        false,
    );
    metadata.sample_time = Some(300);
    audio_req
        .reply
        .send(Some(SetupResponse { streams: vec![metadata] }))
        .unwrap();
    let (screen, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    drive(&mut f.manager, |m| m.pending_audio_anchors.is_some()).await;
    let request = timeout(LIMIT, &mut request).await.unwrap().unwrap();
    assert_eq!(request.source_stream_id, 8);
    assert_eq!(request.car_setup.stream_connection_id, audio.stream_connection_id);
    assert_eq!(request.car_setup.sample_time, Some(300));
    assert_eq!(request.epoch, 1);
    assert_eq!(request.format, AudioFormat::PCM_48000_STEREO);
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::AwaitingMirror);
    assert!(!f.manager.overlay.normal_screen_allowed());
    assert!(screen.try_read(&mut [0; 1]).is_err());
    assert!(data.try_recv(&mut [0; 1]).is_err());
    (port, request, screen, data, ctrl)
}
fn synthetic_evidence(f: &Fixture, source: &Source, request: &AudioAnchorRequest) -> AudioAnchorEvidence {
    let stamp = NtpU64::from_monotonic_nanos(source.origin.elapsed().as_nanos() as i128);
    let pts = f
        .manager
        .pending_audio_anchors
        .as_ref()
        .unwrap()
        .source
        .map_source_timestamp(stamp)
        .unwrap();
    AudioAnchorEvidence {
        epoch: request.epoch,
        source_stream_id: request.source_stream_id,
        car_stream_id: request.car_setup.stream_connection_id,
        observed_at: Instant::now(),
        source_anchor: crate::airplay_audio::AudioAnchor {
            rtp_timestamp: 10,
            source_timestamp: stamp,
        },
        car_anchor: crate::airplay_audio_output::CarAudioAnchor { pts, sample_time: 300 },
        ssrc: 42,
    }
}
async fn finish_av_cleanup(f: &mut Fixture, port: &mut MirrorOwnerPort, screen: &mut TcpStream) {
    // Both reservations must be released before the car may be restored.
    let mut types = Vec::new();
    for _ in 0..2 {
        let req = car_request(f, RtspMethod::Teardown).await;
        types.push(req.teardown.as_ref().unwrap().streams[0].stream_type);
        assert!(f.manager.acknowledge_airplay_restored(1).is_err());
        req.reply.send(None).unwrap();
    }
    assert!(types.contains(&StreamType::Screen) && types.contains(&StreamType::MainAudio));
    expect_screen_eof(screen).await;
    drive(&mut f.manager, |m| m.mirror_cleanup_ack == Some(1)).await;
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::RestoreRequired);
    assert!(!f.manager.overlay.normal_screen_allowed());
    let reply = port.try_restored(1).unwrap();
    timeout(LIMIT, f.manager.mirror_requests.sleep())
        .await
        .unwrap();
    f.manager.reconcile_airplay_owner();
    assert_eq!(timeout(LIMIT, reply).await.unwrap().unwrap(), Ok(()));
}
#[tokio::test]
async fn manager_audio_anchors_acquired_only_after_negotiation() {
    let mut f = fixture().await;
    let (mut source, admission, mut publisher, request) = source_impl(true).await;
    let (mut port, request, mut screen, data, _ctrl) = await_audio_anchor(&mut f, admission, request.unwrap()).await;
    let evidence = synthetic_evidence(&f, &source, &request);
    let car_id = evidence.car_stream_id;
    use catplay_carplay::rtp::{AsRtpPacket, RtpChaChaDecoder, RtpHeader};
    let secret = source._receiver.pairing.shared_secret().unwrap();
    let mut sender = RtpChaChaDecoder::new(secret, 8, false);
    let mut packet = [0; 1500];
    packet[12..16].copy_from_slice(&[0x7f, 0xff, 0x80, 0]);
    let bytes = sender
        .encode_rtp_payload_in_place(
            &mut packet,
            4,
            &RtpHeader {
                version: 2,
                padding: false,
                extension: false,
                csrc_count: 0,
                marker: false,
                payload_type: StreamType::MainAudio as u8,
                sequence_number: 1,
                timestamp: 10,
                ssrc: 42,
            },
        )
        .unwrap();
    source._audio.as_ref().unwrap().0.send(bytes).await.unwrap();
    // Queued source PCM must not be consumed or emitted before evidence.
    tick(&mut f.manager).await;
    assert!(data.try_recv(&mut [0; 1500]).is_err());
    assert_eq!(f.manager.overlay.mirror_phase(), DisplayPhase::AwaitingMirror);
    assert!(request.reply.send(Ok(evidence)).is_ok());
    drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::Mirroring).await;
    assert!(f.manager.pending_audio_anchors.is_none());
    let mut packet = [0; 1500];
    let n = timeout(LIMIT, async {
        loop {
            tick(&mut f.manager).await;
            match data.try_recv(&mut packet) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => tokio::task::yield_now().await,
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .unwrap();
    let mut decoder = RtpChaChaDecoder::new([7; 32], car_id, true);
    let decoded = decoder.decode_rtp_payload(&mut packet[..n]).unwrap();
    assert_eq!(decoded.header().timestamp, 300);
    assert_eq!(decoded.payload(), &[0x7f, 0xff, 0x80, 0]);
    publisher.revoke();
    finish_av_cleanup(&mut f, &mut port, &mut screen).await;
    expect_screen_eof(&mut source.phone).await;
}
#[tokio::test]
async fn manager_audio_anchor_wrong_stream_or_stale_observation_revokes() {
    for stale in [false, true] {
        let mut f = fixture().await;
        let (mut source, admission, _publisher, request) = source_impl(true).await;
        let (mut port, request, mut screen, _data, _ctrl) = await_audio_anchor(&mut f, admission, request.unwrap()).await;
        let mut evidence = synthetic_evidence(&f, &source, &request);
        if stale {
            evidence.observed_at = request.issued_at - Duration::from_nanos(1);
        } else {
            evidence.car_stream_id ^= 1;
        }
        assert!(request.reply.send(Ok(evidence)).is_ok());
        drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::RestoreRequired).await;
        finish_av_cleanup(&mut f, &mut port, &mut screen).await;
        expect_screen_eof(&mut source.phone).await;
    }
}
#[tokio::test]
async fn manager_audio_anchor_timeout_drop_and_authority_revoke() {
    for case in 0..4 {
        let mut f = fixture().await;
        let (mut source, admission, mut publisher, request) = source_impl(true).await;
        let (mut port, request, mut screen, _data, _ctrl) = await_audio_anchor(&mut f, admission, request.unwrap()).await;
        // A timed-out or revoked request cannot be answered later.
        let mut pending = Some(request);
        if case == 0 {
            // Drive the same EventSleeper used by the production selector,
            // with the provider holding the reply open. No active tick.
            let waiter = f.manager.pending_audio_anchors.as_mut().unwrap();
            let deadline = waiter.deadline;
            timeout(LIMIT, waiter.sleep())
                .await
                .unwrap()
                .expect("deadline wake");
            assert!(Instant::now() >= deadline);
        }
        if case == 3 {
            // A same-epoch denial must win even over already queued valid evidence.
            let request = pending.take().unwrap();
            let evidence = synthetic_evidence(&f, &source, &request);
            assert!(request.reply.send(Ok(evidence)).is_ok());
            let now = Instant::now();
            assert!(
                publisher
                    .publish(
                        Authority {
                            epoch: 1,
                            observed_at: now,
                            eligibility: Eligibility::Unknown
                        },
                        now
                    )
                    .is_err()
            );
        }
        if case == 1 {
            pending.take();
        }
        if case == 2 {
            publisher.revoke();
        }
        drive(&mut f.manager, |m| m.overlay.mirror_phase() == DisplayPhase::RestoreRequired).await;
        if let Some(request) = pending {
            assert!(request.reply.send(Err(MirrorError::Permission)).is_err());
        }
        finish_av_cleanup(&mut f, &mut port, &mut screen).await;
        expect_screen_eof(&mut source.phone).await;
    }
}

#[tokio::test]
async fn relay_rejects_unselected_and_retired_phone_operations() {
    let mut f = fixture().await;
    let make_handle = || {
        let (_, clock) = TimingServer::new();
        let (tasks, tasks_rx) = mpsc::unbounded();
        let (close, close_rx) = mpsc::channel(1);
        let handle: AirPlayReceiverHandleRef = std::sync::Arc::new(
            catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
                None, clock, tasks, "lo", false, close,
            ),
        );
        (handle, tasks_rx, close_rx)
    };
    let (ha, _ta, _ca) = make_handle();
    let (hb, _tb, _cb) = make_handle();
    let (hc, _tc, _cc) = make_handle();
    let a = PhoneSession::default();
    let b = PhoneSession::default();
    let c = PhoneSession::default();
    let op = |source: &PhoneSession, action| TxAdapterOp { source: source.clone(), action };
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(op(&a, TxAdapterAction::IphoneConnected { handle: ha, admitted }));
    assert!(result.await.unwrap().is_ok());
    assert!(f.manager.phone_source.as_ref().unwrap().same(&a));
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(op(&b, TxAdapterAction::IphoneConnected { handle: hb, admitted }));
    assert!(result.await.unwrap().is_err());
    assert!(b.retired());
    f.manager.dispatch_tx_op(op(&b, TxAdapterAction::IphoneDisconnected));
    assert!(f.manager.phone_source.as_ref().unwrap().same(&a));

    f.manager.dispatch_tx_op(op(&a, TxAdapterAction::IphoneDisconnected));
    assert!(a.retired());
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(op(&c, TxAdapterAction::IphoneConnected { handle: hc, admitted }));
    assert!(f.manager.pending_phone_drain.is_some());
    assert!(f.manager.pending_phone_admission.is_some());
    assert!(f.manager.phone_source.is_none(), "replacement must wait for downstream drain");
    drive(&mut f.manager, |m| m.pending_phone_drain.is_none()).await;
    assert!(result.await.unwrap().is_ok());
    f.manager.dispatch_tx_op(op(&a, TxAdapterAction::IphoneDisconnected));
    assert!(f.manager.phone_source.as_ref().unwrap().same(&c));
    let (enabled, result) = oneshot::channel();
    f.manager.dispatch_tx_op(op(&a, TxAdapterAction::NegotiateFeatures { offered: vec![], enabled }));
    assert!(result.await.is_err(), "stale negotiation must not reach selected output");
    assert!(f.manager.iphone_peer.is_some());
}

#[tokio::test]
async fn relay_abandoned_admission_does_not_claim_output() {
    let mut f = fixture().await;
    let (_, clock) = TimingServer::new();
    let (tasks, _tasks_rx) = mpsc::unbounded();
    let (close, _close_rx) = mpsc::channel(1);
    let handle = std::sync::Arc::new(catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
        None, clock, tasks, "lo", false, close,
    ));
    let source = PhoneSession::default();
    let (admitted, result) = oneshot::channel();
    drop(result);
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: source.clone(),
        action: TxAdapterAction::IphoneConnected { handle, admitted },
    });
    assert!(source.retired());
    assert!(f.manager.phone_source.is_none());
    assert!(f.manager.iphone_peer.is_none());
}

#[tokio::test]
async fn relay_pending_claim_waits_for_drain_and_can_be_abandoned() {
    let mut f = fixture().await;
    let make_handle = || {
        let (_, clock) = TimingServer::new();
        let (tasks, _tasks_rx) = mpsc::unbounded();
        let (close, _close_rx) = mpsc::channel(1);
        let handle: AirPlayReceiverHandleRef = std::sync::Arc::new(
            catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
                None, clock, tasks, "lo", false, close,
            ),
        );
        handle
    };
    let (done, drain) = oneshot::channel();
    f.manager.pending_phone_drain = Some(drain);
    let a = PhoneSession::default();
    let b = PhoneSession::default();
    let c = PhoneSession::default();
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::IphoneConnected { handle: make_handle(), admitted },
    });
    let (admitted, rejected) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: b.clone(),
        action: TxAdapterAction::IphoneConnected { handle: make_handle(), admitted },
    });
    assert!(rejected.await.unwrap().is_err());
    assert!(b.retired());
    assert!(f.manager.phone_source.is_none());
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(), action: TxAdapterAction::IphoneDisconnected,
    });
    assert!(result.await.is_err());
    assert!(a.retired());
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: c.clone(),
        action: TxAdapterAction::IphoneConnected { handle: make_handle(), admitted },
    });
    assert!(f.manager.phone_source.is_none());
    drop(result);
    done.send(()).unwrap();
    f.manager.pending_phone_drain.sleep().await;
    f.manager.reconcile().await.unwrap();
    assert!(c.retired());
    assert!(f.manager.phone_source.is_none());
    assert!(f.manager.pending_phone_admission.is_none());
}

#[tokio::test]
async fn relay_dropped_drain_is_not_admission_acknowledgement() {
    let mut f = fixture().await;
    let (done, drain) = oneshot::channel();
    f.manager.pending_phone_drain = Some(drain);
    let (_, clock) = TimingServer::new();
    let (tasks, _tasks_rx) = mpsc::unbounded();
    let (close, _close_rx) = mpsc::channel(1);
    let handle = std::sync::Arc::new(catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
        None, clock, tasks, "lo", false, close,
    ));
    let source = PhoneSession::default();
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: source.clone(),
        action: TxAdapterAction::IphoneConnected { handle, admitted },
    });
    drop(done);
    f.manager.pending_phone_drain.sleep().await;
    assert!(f.manager.reconcile().await.is_err());
    assert!(f.manager.phone_source.is_none());
    drop(f.manager);
    assert!(source.retired());
    assert!(result.await.is_err());
}

#[tokio::test]
async fn relay_queued_alt_setup_and_command_are_fenced_after_disconnect() {
    let mut f = fixture().await;
    let _normal = normal_screen(&mut f).await;
    let make_handle = || {
        let (_, clock) = TimingServer::new();
        let (tasks, _tasks_rx) = mpsc::unbounded();
        let (close, _close_rx) = mpsc::channel(1);
        let handle: AirPlayReceiverHandleRef = std::sync::Arc::new(
            catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
                None, clock, tasks, "lo", false, close,
            ),
        );
        handle
    };
    let a = PhoneSession::default();
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::IphoneConnected { handle: make_handle(), admitted },
    });
    assert!(result.await.unwrap().is_ok());

    // Both operations stay queued until the manager runs the tx queue.
    let (_alt_tx, channel) = mpsc::unbounded();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::AltScreenChannel { channel, uuid: Some("fixture".into()) },
    });
    let (response, command_reply) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::Command {
            command: catplay_carplay::msg::Command::UnduckAudio(catplay_carplay::msg::CommandUnduckAudio {
                duration_ms: 0.0,
                volume: 1.0,
            }),
            response,
        },
    });
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(), action: TxAdapterAction::IphoneDisconnected,
    });
    assert!(a.retired());
    drive(&mut f.manager, |m| m.pending_phone_drain.is_none()).await;

    // Disconnect resets manager-owned modes and intentionally sends one
    // ModesChanged POST to the car. Stale queued work from the retired phone
    // must not reach the car, and the command caller is released by a closed
    // response rather than a fabricated car response.
    let modes = timeout(LIMIT, f.requests.recv())
        .await
        .expect("expected disconnect ModesChanged")
        .expect("car request channel open");
    assert_eq!(modes.method, RtspMethod::Post);
    assert!(
        matches!(&modes.command, Some(Command::ModesChanged(_))),
        "unexpected car request after disconnect: {:?}",
        modes.command
    );
    modes.reply.send(None).unwrap();
    drive(&mut f.manager, |m| m.tx_idle() && m.tx_queue.is_empty()).await;
    assert!(f.requests.try_recv().is_err(), "retired phone reached the car");
    assert!(command_reply.await.is_err());
    assert!(f.manager.phone_source.is_none());
    assert!(f.manager.iphone_peer.is_none());
}

#[tokio::test]
async fn relay_replacement_waits_for_actual_alt_screen_teardown_ack() {
    let mut f = fixture().await;
    let _normal = normal_screen(&mut f).await;
    let make_handle = || {
        let (_, clock) = TimingServer::new();
        let (tasks, tasks_rx) = mpsc::unbounded();
        let (close, close_rx) = mpsc::channel(1);
        let handle: AirPlayReceiverHandleRef = std::sync::Arc::new(
            catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(
                None, clock, tasks, "lo", false, close,
            ),
        );
        (handle, tasks_rx, close_rx)
    };
    let a = PhoneSession::default();
    let b = PhoneSession::default();
    let (ha, _ta, _ca) = make_handle();
    let (hb, _tb, _cb) = make_handle();
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::IphoneConnected { handle: ha, admitted },
    });
    assert!(result.await.unwrap().is_ok());
    let (_alt_tx, channel) = mpsc::unbounded();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::AltScreenChannel { channel, uuid: Some("fixture".into()) },
    });
    let request = car_request(&mut f, RtspMethod::Setup).await;
    let setup = request.setup.unwrap();
    let [StreamDescription::Screen(screen)] = setup.streams.as_slice() else {
        panic!("expected alternate screen setup");
    };
    assert_eq!(screen.stream_type, StreamType::AltScreen);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    request.reply.send(Some(SetupResponse {
        streams: vec![StreamDescriptionResponse::new_screen(
            StreamType::AltScreen, listener.local_addr().unwrap().port(),
        )],
    })).unwrap();
    let (mut old_screen, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    drive(&mut f.manager, |m| m.alt_screen.status_state() == crate::status::DisplayState::Active).await;

    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(), action: TxAdapterAction::IphoneDisconnected,
    });
    let (admitted, mut result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: b.clone(),
        action: TxAdapterAction::IphoneConnected { handle: hb, admitted },
    });
    let teardown = car_request(&mut f, RtspMethod::Teardown).await;
    assert_eq!(teardown.teardown.as_ref().unwrap().streams[0].stream_type, StreamType::AltScreen);
    expect_screen_eof(&mut old_screen).await;
    for _ in 0..4 {
        tick(&mut f.manager).await;
        assert!(f.manager.phone_source.is_none());
        assert!(f.manager.pending_phone_drain.is_some());
        assert!(f.manager.pending_phone_admission.is_some());
        assert!((&mut result).now_or_never().is_none());
    }
    assert!(f.requests.try_recv().is_err());
    teardown.reply.send(None).unwrap();
    drive(&mut f.manager, |m| m.pending_phone_drain.is_none()).await;
    assert!(result.await.unwrap().is_ok());
    assert!(f.manager.phone_source.as_ref().unwrap().same(&b));
    assert!(a.retired());
    assert!(!b.retired());
}

#[tokio::test]
async fn phone_disconnect_tears_down_stream_130_before_reconnect_setup() {
    let mut f = fixture().await;
    // Keep the fixture focused on the playback stream: no automatic main
    // screen SETUP competing for the mock car request channel.
    f.manager.modes.modes_mut().screen = ResourceManager::new(
        ResourceState::AccessoryHas,
        ResourceConstraint::Anytime,
        ResourceConstraint::Anytime,
    );
    let make_handle = || {
        let (_, clock) = TimingServer::new();
        let (tasks, _tasks_rx) = mpsc::unbounded();
        let (close, _close_rx) = mpsc::channel(1);
        let handle: AirPlayReceiverHandleRef = std::sync::Arc::new(
            catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(None, clock, tasks, "lo", false, close),
        );
        handle
    };
    let playback = |client: &str| {
        StreamDescriptionPlayback::from_value(Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from(130u64)),
            ("clientTypeUUID", Value::from("A6B27562-B43A-4F2D-B75F-82391E250194")),
            ("clientUUID", Value::from(client)),
        ])))
        .unwrap()
    };
    let a = PhoneSession::default();
    let ha = make_handle();
    let (admitted, result) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::IphoneConnected { handle: ha, admitted },
    });
    assert!(result.await.unwrap().is_ok());
    f.manager.iphone_features = vec![ControllerFeature::VideoPlayback];

    let (response_tx, setup_a) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::SetupPlayback {
            request: playback("phone-a"),
            response: response_tx,
        },
    });
    let request = car_request_skipping_modes(&mut f, RtspMethod::Setup).await;
    let [StreamDescription::Playback(descriptor)] = request.setup.as_ref().unwrap().streams.as_slice() else {
        panic!("expected stream 130 setup");
    };
    assert_eq!(descriptor.stream_type(), StreamType::VideoPlayback);
    assert_eq!(descriptor.client_uuid(), Some("phone-a"));
    request
        .reply
        .send(Some(SetupResponse {
            streams: vec![StreamDescriptionResponse::new_playback(555)],
        }))
        .unwrap();
    drive(&mut f.manager, |m| m.tx_idle() && m.tx_queue.is_empty()).await;
    assert_eq!(timeout(LIMIT, setup_a).await.unwrap().unwrap().unwrap().stream_id, Some(555));

    // Disconnect phone A and immediately try to admit phone B. The manager
    // must send TEARDOWN(type 130, streamID 555) before admitting B.
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: a.clone(),
        action: TxAdapterAction::IphoneDisconnected,
    });
    // Keep the fixture focused on playback teardown instead of an automatic
    // main-screen ModesChanged/SETUP after the peer's mode reset.
    f.manager.modes.modes_mut().screen = ResourceManager::new(
        ResourceState::AccessoryHas,
        ResourceConstraint::Anytime,
        ResourceConstraint::Anytime,
    );
    f.manager.modes.clear_dirty();
    let b = PhoneSession::default();
    let hb = make_handle();
    let (admitted, result_b) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: b.clone(),
        action: TxAdapterAction::IphoneConnected { handle: hb, admitted },
    });

    let teardown = car_request_skipping_modes(&mut f, RtspMethod::Teardown).await;
    let teardown_payload = teardown.teardown.as_ref().unwrap();
    assert_eq!(teardown_payload.streams[0].stream_type, StreamType::VideoPlayback);
    assert_eq!(teardown_payload.streams[0].stream_id, Some(555));
    teardown.reply.send(None).unwrap();
    drive(&mut f.manager, |m| m.pending_phone_drain.is_none()).await;
    assert!(timeout(LIMIT, result_b).await.unwrap().unwrap().is_ok());
    assert!(f.manager.phone_source.as_ref().unwrap().same(&b));
    f.manager.iphone_features = vec![ControllerFeature::VideoPlayback];

    let (response_tx, setup_b) = oneshot::channel();
    f.manager.dispatch_tx_op(TxAdapterOp {
        source: b.clone(),
        action: TxAdapterAction::SetupPlayback {
            request: playback("phone-b"),
            response: response_tx,
        },
    });
    let request = car_request_skipping_modes(&mut f, RtspMethod::Setup).await;
    let [StreamDescription::Playback(descriptor)] = request.setup.as_ref().unwrap().streams.as_slice() else {
        panic!("expected reconnect stream 130 setup");
    };
    assert_eq!(descriptor.client_uuid(), Some("phone-b"));
    request
        .reply
        .send(Some(SetupResponse {
            streams: vec![StreamDescriptionResponse::new_playback(556)],
        }))
        .unwrap();
    drive(&mut f.manager, |m| m.tx_idle() && m.tx_queue.is_empty()).await;
    assert_eq!(timeout(LIMIT, setup_b).await.unwrap().unwrap().unwrap().stream_id, Some(556));
}

// -- audiov2::audio_proxy pending_mic -------------------------------------
// AudioProxyUtil::open_audio needs a live AirPlayTransmitterProxy, so this
// synthetic head unit is the offline fixture; a second RTSP mock would
// duplicate it. The assertions are on the car SETUP and the returned mic.

async fn respond_audio_setup(f: &mut Fixture, expected_duplex: bool) -> (UdpSocket, UdpSocket) {
    let request = f.requests.recv().await.expect("car setup request");
    assert_eq!(request.method, RtspMethod::Setup);
    let setup = request.setup.unwrap();
    let [StreamDescription::Audio(audio)] = setup.streams.as_slice() else {
        panic!("expected audio setup");
    };
    assert_eq!(audio.input, expected_duplex, "input flag must track the duplex handoff");
    let data = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let control = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    request
        .reply
        .send(Some(SetupResponse {
            streams: vec![StreamDescriptionResponse::new_audio(
                audio.stream_type,
                audio.stream_connection_id,
                data.local_addr().unwrap().port(),
                control.local_addr().unwrap().port(),
                false,
                false,
            )],
        }))
        .unwrap();
    (data, control)
}

async fn proxy_audio_returns_microphone(f: &mut Fixture, duplex: bool) -> bool {
    let car: AirPlayTransmitterProxyRef = f.manager.car_state.as_ref().clone();
    let source = PhoneSession::default();
    let lease = source.claim_output().unwrap();
    let opening = crate::audiov2::AudioProxyUtil::open_audio(
        car,
        Duration::from_millis(250),
        StreamType::MainAudio,
        AudioType::Telephony,
        AudioFormat::PCM_48000_STEREO,
        AudioFormat::PCM_48000_STEREO.as_asbd().unwrap(),
        duplex,
        None,
        &lease,
    );
    let (result, _car_streams) = tokio::join!(opening, respond_audio_setup(f, duplex));
    let (_player, microphone) = result.unwrap();
    microphone.is_some()
}

#[tokio::test]
async fn audio_proxy_duplex_hands_back_a_pending_microphone() {
    let mut f = fixture().await;

    assert!(
        proxy_audio_returns_microphone(&mut f, true).await,
        "duplex open_audio must pre-initialize the microphone for open_microphone"
    );
}

#[tokio::test]
async fn audio_proxy_simplex_has_no_pending_microphone() {
    let mut f = fixture().await;

    assert!(
        !proxy_audio_returns_microphone(&mut f, false).await,
        "simplex open_audio must not allocate a microphone"
    );
}

async fn observed_audio_routes(duplex: bool) -> crate::audio_diagnostics::AudioDiagnosticsV1 {
    use crate::status::{Dimensions, RuntimeStatus};
    let mut f = fixture().await;
    let runtime = RuntimeStatus::new();
    let car_status = runtime
        .publisher()
        .car_connected(Dimensions::default(), false);
    let observer = car_status.begin_audio().unwrap();
    let car: AirPlayTransmitterProxyRef = f.manager.car_state.as_ref().clone();
    let source = PhoneSession::default();
    let lease = source.claim_output().unwrap();
    let opening = crate::audiov2::AudioProxyUtil::open_audio(
        car,
        Duration::from_millis(250),
        StreamType::MainAudio,
        AudioType::Default,
        AudioFormat::PCM_48000_STEREO,
        AudioFormat::PCM_48000_STEREO.as_asbd().unwrap(),
        duplex,
        Some(observer.clone()),
        &lease,
    );
    let (result, _car_streams) = tokio::join!(opening, respond_audio_setup(&mut f, duplex));
    let (_player, microphone) = result.unwrap();
    assert_eq!(microphone.is_some(), duplex);
    runtime.heartbeat();
    runtime
        .reader()
        .read_audio(Duration::from_secs(60))
        .expect("observed audio")
        .snapshot
}

#[tokio::test]
async fn audio_proxy_output_only_records_output_route_without_inventing_input() {
    let snapshot = observed_audio_routes(false).await;
    assert_eq!(snapshot.output_route, "headunit");
    assert_eq!(snapshot.input_route, "unknown");
    assert_eq!(snapshot.sample_rate_hz, Some(48_000));
    assert_eq!(snapshot.channels, Some(2));
}

#[tokio::test]
async fn audio_proxy_duplex_records_both_negotiated_routes() {
    let snapshot = observed_audio_routes(true).await;
    assert_eq!(snapshot.output_route, "headunit");
    assert_eq!(snapshot.input_route, "headunit");
}

// ---- Native session home (#1153) -------------------------------------------------

mod session_home {
    use super::*;
    use crate::ui::native_dashboard::controller::{Controller, SessionScreen};
    use crate::ui::native_dashboard::theme::Theme;
    use catplay_carplay::msg::CommandSetNightMode;
    use catplay_carplay::msg::{CommandHidSendReport, CommandRequestUI, HidDevice};
    use catplay_carplay::carplay_rx::AirPlayReceiverHandle;
    use catplay_carplay::clock::MediaClockBox;
    use catplay_carplay::modes::{AirPlayModeState, AppState, ChangeModes, Resource};
    use catplay_carplay::rtsp_frame::{RtspFuture, RtspResult};
    use std::sync::{Arc, Mutex};

    /// What the manager sent to the phone, in order.
    #[derive(Debug, Clone, PartialEq)]
    enum ToPhone {
        Command(CommandType),
        Hid,
        Keyframe,
        RequestUi,
        Modes,
    }

    /// Phone handle that records everything the manager sends it and
    /// otherwise behaves like a handle with no events channel.
    struct Recording {
        inner: AirPlayReceiverHandleRef,
        log: Arc<Mutex<Vec<ToPhone>>>,
        hids: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
    }
    impl Recording {
        fn push(&self, e: ToPhone) {
            self.log.lock().unwrap().push(e);
        }
    }
    #[async_trait]
    impl AirPlayReceiverHandle for Recording {
        fn media_clock(&self) -> MediaClockBox {
            self.inner.media_clock()
        }
        fn send_command(&self, cmd: Command) -> RtspResult<RtspFuture> {
            if let Command::HidSendReport(h) = &cmd {
                self.hids.lock().unwrap().push((h.uuid.clone(), h.hid_report.as_ref().to_vec()));
            }
            self.push(ToPhone::Command(cmd.get_type()));
            self.inner.send_command(cmd)
        }
        fn send_command_and_forget(&self, cmd: Command) {
            if let Command::HidSendReport(h) = &cmd {
                self.hids.lock().unwrap().push((h.uuid.clone(), h.hid_report.as_ref().to_vec()));
            }
            self.push(ToPhone::Command(cmd.get_type()));
        }
        fn send_hid_report(&self, _ts: Instant, _device: &HidDevice, _report: &[u8]) {
            self.push(ToPhone::Hid)
        }
        fn send_iap2(&self, csm: catplay_csm::decoder::CsmPacketBox) {
            self.inner.send_iap2(csm)
        }
        fn request_keyframe(&self) {
            self.push(ToPhone::Keyframe)
        }
        fn request_display_keyframe(&self, _uuid: &str) {
            self.push(ToPhone::Keyframe)
        }
        fn request_ui(&self, _url: &str) {
            self.push(ToPhone::RequestUi)
        }
        fn close(&self, err: RtspError) {
            self.inner.close(err)
        }
        fn iface(&self) -> &str {
            "lo"
        }
        fn is_wireless(&self) -> bool {
            true
        }
        async fn change_modes(&self, _modes: ChangeModes) -> RtspResult<AirPlayModeState> {
            self.push(ToPhone::Modes);
            Err(RtspError::NotSupported)
        }
        async fn change_resource_mode(&self, _resource: Resource) -> RtspResult<AirPlayModeState> {
            self.push(ToPhone::Modes);
            Err(RtspError::NotSupported)
        }
        async fn change_app_state(&self, _app_state: AppState) -> RtspResult<AirPlayModeState> {
            self.push(ToPhone::Modes);
            Err(RtspError::NotSupported)
        }
        fn is_car(&self) -> bool {
            false
        }
        fn is_mirroring(&self) -> bool {
            false
        }
    }

    struct Phone {
        source: PhoneSession,
        log: Arc<Mutex<Vec<ToPhone>>>,
        hids: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
    }
    impl Phone {
        fn take_hids(&self) -> Vec<(String, Vec<u8>)> {
            std::mem::take(&mut *self.hids.lock().unwrap())
        }
        fn take(&self) -> Vec<ToPhone> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }
    }

    const SELECT: [u8; 2] = [1, 0];
    const NEXT: [u8; 2] = [0, 1];
    const NEUTRAL: [u8; 2] = [0, 0];

    fn enable_dashboard(f: &mut Fixture) {
        let display = Display {
            uuid: "fixture".into(),
            width_pixels: 800,
            height_pixels: 480,
            ..Default::default()
        };
        let device = HidDevice {
            uuid: "knob".into(),
            display_uuid: "fixture".into(),
            hid_descriptor: catplay_hid::KnobMinimalReport::descriptor().into(),
            ..Default::default()
        };
        f.manager.overlay.set_dashboard(Some(Controller::negotiate(&display, &[device]).unwrap()));
    }

    /// Negotiates a touch screen ("touch") as the dashboard input.
    fn enable_touch_dashboard(f: &mut Fixture) {
        let display = Display {
            uuid: "fixture".into(),
            width_pixels: 800,
            height_pixels: 480,
            ..Default::default()
        };
        let device = HidDevice {
            uuid: "touch".into(),
            display_uuid: "fixture".into(),
            hid_descriptor: catplay_hid::TouchScreenSingleReport::descriptor(999, 999).into(),
            ..Default::default()
        };
        f.manager.overlay.set_dashboard(Some(Controller::negotiate(&display, &[device]).unwrap()));
    }

    async fn connect(f: &mut Fixture) -> Phone {
        let (_, clock) = TimingServer::new();
        let (tasks, _tasks_rx) = mpsc::unbounded();
        let (close, _close_rx) = mpsc::channel(1);
        let inner: AirPlayReceiverHandleRef = std::sync::Arc::new(
            catplay_carplay::carplay_rx::sink::AirPlayReceiverHandleImpl::new(None, clock, tasks, "lo", false, close),
        );
        let log = Arc::new(Mutex::new(Vec::new()));
        let hids = Arc::new(Mutex::new(Vec::new()));
        let handle: AirPlayReceiverHandleRef = Arc::new(Recording { inner, log: log.clone(), hids: hids.clone() });
        let phone = PhoneSession::default();
        let (admitted, result) = oneshot::channel();
        f.manager.dispatch_tx_op(TxAdapterOp {
            source: phone.clone(),
            action: TxAdapterAction::IphoneConnected { handle, admitted },
        });
        assert!(result.await.unwrap().is_ok());
        Phone { source: phone, log, hids }
    }

    /// Sends a phone command through the real dispatch path and returns the
    /// phone-side response receiver.
    fn phone_command(f: &mut Fixture, phone: &Phone, command: Command) -> oneshot::Receiver<RtspResponse> {
        let (response, rx) = oneshot::channel();
        f.manager.dispatch_tx_op(TxAdapterOp {
            source: phone.source.clone(),
            action: TxAdapterAction::Command { command, response },
        });
        rx
    }

    fn request_ui(url: Option<&str>) -> Command {
        Command::RequestUI(CommandRequestUI { url: url.map(Into::into) })
    }

    async fn settle(f: &mut Fixture) {
        drive(&mut f.manager, |m| m.tx_idle() && m.tx_queue.is_empty()).await;
    }

    /// A car HID report through the same dispatch the head unit's commands use.
    async fn car_knob(f: &mut Fixture, report: [u8; 2]) -> RtspResponse {
        car_report(f, "knob", &report).await
    }

    async fn car_report(f: &mut Fixture, uuid: &str, report: &[u8]) -> RtspResponse {
        let (queue, drain) = CommandQueue::new();
        // Car HID reports carry the car clock; unstamped input cannot be ordered
        // against what was on screen and is never acted on.
        let stamp = f.manager.car_media_clock.encode_local(Instant::now()).0;
        let command = Command::HidSendReport(CommandHidSendReport {
            hid_report: report.to_vec().into(),
            timestamp: Some(stamp),
            uuid: uuid.into(),
        });
        let run = tokio::spawn(async move { queue.run(command).await });
        let pending = timeout(LIMIT, async {
            loop {
                if let Some(p) = drain.pop() {
                    return p;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        f.manager.dispatch_car_command(pending).await;
        run.await.unwrap().unwrap().unwrap()
    }

    /// Lets the renderer deliver the visible session screen so input is accepted.
    async fn present(f: &mut Fixture) {
        let deadline = tokio::time::Instant::now() + LIMIT;
        while !f.manager.overlay.session_screen_visible() {
            assert!(tokio::time::Instant::now() < deadline, "session screen never rendered");
            if let Some(req) = next_car_request(f, Duration::from_millis(5)).await {
                panic!("unexpected car request while presenting: {:?}", req.command);
            }
        }
        // The frame becomes visible a little after it is submitted.
        no_car_request(f).await;
    }

    async fn press(f: &mut Fixture, report: [u8; 2]) -> Option<CarRequest> {
        car_knob(f, NEUTRAL).await;
        car_knob(f, report).await;
        car_knob(f, NEUTRAL).await;
        next_car_request(f, Duration::from_millis(60)).await
    }

    /// Runs the manager and answers the car's ModesChanged and /feedback bookkeeping posts.
    /// Returns the first other car request, if one arrives within `window`.
    async fn next_car_request(f: &mut Fixture, window: Duration) -> Option<CarRequest> {
        let deadline = tokio::time::Instant::now() + window;
        while tokio::time::Instant::now() < deadline {
            // The shared tick does not poll the overlay's render worker slot.
            let _ = f.manager.overlay.sleep().now_or_never();
            tick(&mut f.manager).await;
            if let Ok(req) = f.requests.try_recv() {
                if req.url == "/feedback" || matches!(&req.command, Some(Command::ModesChanged(_))) {
                    req.reply.send(None).unwrap();
                    continue;
                }
                return Some(req);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        None
    }

    async fn no_car_request(f: &mut Fixture) {
        if let Some(req) = next_car_request(f, Duration::from_millis(150)).await {
            panic!("unexpected car request {:?}", req.command);
        }
    }

    async fn expect_request_ui_none(f: &mut Fixture) -> CarRequest {
        let req = next_car_request(f, LIMIT).await.expect("car RequestUI");
        assert!(
            matches!(&req.command, Some(Command::RequestUI(r)) if r.url.is_none()),
            "car got {:?} {} {:?} {:?}",
            req.method,
            req.url,
            req.command,
            req.setup.as_ref().map(|s| s.streams.len())
        );
        req
    }

    /// A single-contact report for the 999x999 test touch screen.
    fn touch_at(down: bool, x: u16, y: u16) -> [u8; 5] {
        let [x0, x1] = x.to_le_bytes();
        let [y0, y1] = y.to_le_bytes();
        [u8::from(down), x0, x1, y0, y1]
    }

    /// The head unit's live day/night switch, through the real dispatch. The
    /// response belongs to the phone when one is connected, so it is not awaited.
    async fn car_night_mode(f: &mut Fixture, night_mode: bool) {
        let (queue, drain) = CommandQueue::new();
        let command = Command::SetNightMode(CommandSetNightMode { night_mode });
        tokio::spawn(async move { queue.run(command).await });
        let pending = timeout(LIMIT, async {
            loop {
                if let Some(p) = drain.pop() {
                    return p;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        f.manager.dispatch_car_command(pending).await;
    }

    async fn repainted(f: &mut Fixture, theme: Theme) {
        let deadline = tokio::time::Instant::now() + LIMIT * 5;
        while f.manager.overlay.delivered_theme() != Some(theme) {
            assert!(tokio::time::Instant::now() < deadline, "{theme:?} never delivered");
            run_for(f, Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn night_mode_rethemes_the_idle_page_and_keeps_the_focus() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        assert_eq!(f.manager.overlay.theme(), Theme::Night, "unreported night mode");
        step(&mut f, NEXT).await;
        visible(&mut f).await;
        let shown = f.manager.overlay.overlay_state();
        for (night_mode, theme) in [(false, Theme::Day), (true, Theme::Night), (false, Theme::Day)] {
            car_night_mode(&mut f, night_mode).await;
            assert_eq!(f.manager.overlay.theme(), theme);
            repainted(&mut f, theme).await;
            assert_eq!(f.manager.overlay.overlay_state(), shown);
        }
    }

    #[tokio::test]
    async fn night_mode_switch_keeps_session_focus_and_a_held_touch() {
        let mut f = fixture().await;
        enable_touch_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        present(&mut f).await;
        let shown = f.manager.overlay.overlay_state();

        // Finger down on "Back to car", day mode arrives, finger up.
        let down = touch_at(true, 719, 833);
        car_report(&mut f, "touch", &touch_at(false, 719, 833)).await;
        car_report(&mut f, "touch", &down).await;
        car_night_mode(&mut f, false).await;
        repainted(&mut f, Theme::Day).await;
        assert_eq!(f.manager.overlay.overlay_state(), shown, "focus and screen unchanged");
        assert!(f.manager.overlay.captures_hid());
        car_report(&mut f, "touch", &touch_at(false, 719, 833)).await;
        expect_request_ui_none(&mut f).await.reply.send(None).unwrap();
    }

    #[tokio::test]
    async fn absent_url_request_opens_the_session_home_and_is_not_proxied() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let response = phone_command(&mut f, &phone, request_ui(None));
        let response = timeout(LIMIT, response).await.unwrap().unwrap();
        assert_eq!(response.status, HttpStatus::Ok);
        assert!(f.manager.overlay.captures_hid());
        settle(&mut f).await;
        no_car_request(&mut f).await;
        // Repeated entry is idempotent and still answers the phone.
        let again = phone_command(&mut f, &phone, request_ui(None));
        assert_eq!(timeout(LIMIT, again).await.unwrap().unwrap().status, HttpStatus::Ok);
        no_car_request(&mut f).await;
        assert!(f.manager.overlay.captures_hid());
    }

    #[tokio::test]
    async fn url_request_and_disabled_dashboard_keep_the_proxy_path() {
        // URL present: proxied even with the dashboard on.
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let _rx = phone_command(&mut f, &phone, request_ui(Some("maps://")));
        let req = car_request(&mut f, RtspMethod::Post).await;
        assert!(matches!(&req.command, Some(Command::RequestUI(r)) if r.url.as_deref() == Some("maps://")));
        assert!(!f.manager.overlay.captures_hid());
        req.reply.send(None).unwrap();

        // Dashboard disabled: an absent URL is proxied unchanged.
        let mut f = fixture().await;
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let _rx = phone_command(&mut f, &phone, request_ui(None));
        let req = car_request(&mut f, RtspMethod::Post).await;
        assert!(matches!(&req.command, Some(Command::RequestUI(r)) if r.url.is_none()));
        assert!(!f.manager.overlay.captures_hid());
        req.reply.send(None).unwrap();
    }

    #[tokio::test]
    async fn without_the_screen_the_request_falls_back_to_the_proxy() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        f.manager.modes.modes_mut().screen = ResourceManager::new(
            ResourceState::AccessoryHas,
            ResourceConstraint::Anytime,
            ResourceConstraint::Anytime,
        );
        let _rx = phone_command(&mut f, &phone, request_ui(None));
        let req = car_request(&mut f, RtspMethod::Post).await;
        assert!(matches!(&req.command, Some(Command::RequestUI(_))));
        assert!(!f.manager.overlay.captures_hid());
        req.reply.send(None).unwrap();
    }

    #[tokio::test]
    async fn retired_phone_request_is_dropped() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        phone.source.retire();
        let rx = phone_command(&mut f, &phone, request_ui(None));
        settle(&mut f).await;
        assert!(!f.manager.overlay.captures_hid());
        no_car_request(&mut f).await;
        assert!(timeout(LIMIT, rx).await.unwrap().is_err(), "no fabricated response");
    }

    #[tokio::test]
    async fn session_input_is_swallowed_and_back_to_car_sends_request_ui_to_the_head_unit() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        present(&mut f).await;
        phone.take();

        // Knob: Resume -> Back to car. Nothing is forwarded.
        assert!(press(&mut f, NEXT).await.is_none());
        present(&mut f).await;
        assert!(f.manager.overlay.captures_hid());
        assert_eq!(phone.take(), vec![], "session input reached the phone");
        let req = match press(&mut f, SELECT).await {
            Some(req) => req,
            None => expect_request_ui_none(&mut f).await,
        };
        // Back to car: the head unit receives the original url-less RequestUI,
        // and the phone is sent no command for it.
        assert_eq!(req.method, RtspMethod::Post);
        assert_eq!(req.url, "/command");
        assert!(
            matches!(&req.command, Some(Command::RequestUI(r)) if r.url.is_none()),
            "car got {:?} {}",
            req.command,
            req.url
        );
        req.reply.send(None).unwrap();
        settle(&mut f).await;
        assert!(!f.manager.overlay.captures_hid(), "session left");
        no_car_request(&mut f).await;
        let sent = phone.take();
        assert!(
            sent.iter().all(|e| *e == ToPhone::Keyframe),
            "phone was sent {sent:?} for back to car"
        );
    }

    #[tokio::test]
    async fn session_pages_keep_input_local_and_return_to_the_session_home() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        present(&mut f).await;
        phone.take();

        // From Resume, two clicks reach Connections; one more each reaches the
        // next page. Select opens it and Select on its Back row returns.
        for clicks in [2, 1, 1] {
            for _ in 0..clicks {
                assert!(press(&mut f, NEXT).await.is_none());
                present(&mut f).await;
            }
            assert!(press(&mut f, SELECT).await.is_none());
            present(&mut f).await;
            assert!(f.manager.overlay.captures_hid());
            assert!(matches!(f.manager.overlay.session_screen_state(), Some(SessionScreen::Page(_))));
            assert!(press(&mut f, SELECT).await.is_none());
            present(&mut f).await;
            assert!(matches!(f.manager.overlay.session_screen_state(), Some(SessionScreen::Home(_))));
        }
        assert!(f.manager.overlay.captures_hid());
        assert_eq!(phone.take(), vec![], "session page input reached the phone");
        no_car_request(&mut f).await;
    }

    /// Waits until the setup guidance frame was delivered to the car display.
    async fn present_setup(f: &mut Fixture) {
        let deadline = tokio::time::Instant::now() + LIMIT;
        while !f.manager.overlay.setup_screen_visible() {
            assert!(tokio::time::Instant::now() < deadline, "setup screen never rendered");
            if let Some(req) = next_car_request(f, Duration::from_millis(5)).await {
                panic!("unexpected car request while presenting: {:?}", req.command);
            }
        }
        no_car_request(f).await;
    }

    #[tokio::test]
    async fn setup_guidance_is_dismissed_by_a_fresh_knob_select_and_returns_to_the_dashboard() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        f.manager.overlay.arm_pairing_setup("Demo phone", Duration::from_secs(60));
        present_setup(&mut f).await;
        // Another device's Select does not dismiss it.
        car_report(&mut f, "other", &NEUTRAL).await;
        car_report(&mut f, "other", &SELECT).await;
        no_car_request(&mut f).await;
        assert!(f.manager.overlay.pairing_setup_active());
        assert!(matches!(f.manager.overlay.overlay_state(), Some(crate::ui::UiState::NativePairingSetup { .. })));
        // Knob Select dismisses the guidance only; no car or phone request follows.
        assert!(press(&mut f, SELECT).await.is_none());
        no_car_request(&mut f).await;
        assert!(!f.manager.overlay.pairing_setup_active());
        assert!(matches!(f.manager.overlay.overlay_state(), Some(crate::ui::UiState::NativeDashboard(_))));
    }

    #[tokio::test]
    async fn expired_setup_guidance_returns_to_the_dashboard_without_input() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        f.manager.overlay.arm_pairing_setup("Demo phone", Duration::from_secs(1));
        present_setup(&mut f).await;
        let deadline = tokio::time::Instant::now() + LIMIT;
        while f.manager.overlay.pairing_setup_active() {
            assert!(tokio::time::Instant::now() < deadline, "setup guidance never expired");
            let _ = next_car_request(&mut f, Duration::from_millis(20)).await;
        }
        let deadline = tokio::time::Instant::now() + LIMIT;
        while !matches!(f.manager.overlay.overlay_state(), Some(crate::ui::UiState::NativeDashboard(_))) {
            assert!(tokio::time::Instant::now() < deadline, "dashboard did not return after expiry");
            let _ = next_car_request(&mut f, Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn back_to_car_with_an_empty_car_reply_closes_the_home_and_it_can_reopen() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        present(&mut f).await;
        assert!(press(&mut f, NEXT).await.is_none());
        present(&mut f).await;
        let req = match press(&mut f, SELECT).await {
            Some(req) => req,
            None => expect_request_ui_none(&mut f).await,
        };
        assert!(matches!(&req.command, Some(Command::RequestUI(r)) if r.url.is_none()));
        // Drop the reply: the mock car still answers with an empty OK body.
        // A send error or 10 s without an answer is a different path: it fails
        // CarManager with CarFailedToRespond like any other car command.
        drop(req);
        settle(&mut f).await;
        assert!(!f.manager.overlay.captures_hid());
        // The phone can open the home again afterwards.
        let rx = phone_command(&mut f, &phone, request_ui(None));
        assert_eq!(timeout(LIMIT, rx).await.unwrap().unwrap().status, HttpStatus::Ok);
        assert!(f.manager.overlay.captures_hid());
    }

    #[tokio::test]
    async fn resume_sends_nothing_to_the_car_requests_a_keyframe_and_input_flows_to_the_phone_again() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        present(&mut f).await;
        phone.take();
        // Resume is the default focus. Nothing reaches the car.
        assert!(press(&mut f, SELECT).await.is_none());
        settle(&mut f).await;
        no_car_request(&mut f).await;
        assert!(!f.manager.overlay.captures_hid());
        let sent = phone.take();
        assert!(sent.contains(&ToPhone::Keyframe), "resume must request a decodable keyframe: {sent:?}");
        assert!(
            !sent.iter().any(|e| matches!(e, ToPhone::Command(CommandType::HidSendReport))),
            "session input leaked on resume: {sent:?}"
        );
        // Later car input belongs to the phone again.
        car_knob(&mut f, NEXT).await;
        settle(&mut f).await;
        assert!(
            phone.take().contains(&ToPhone::Command(CommandType::HidSendReport)),
            "input after resume must reach the phone"
        );
    }

    #[tokio::test]
    async fn phone_disconnect_ends_the_session_and_a_new_phone_starts_clean() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        assert!(f.manager.overlay.captures_hid());
        f.manager.dispatch_tx_op(TxAdapterOp { source: phone.source.clone(), action: TxAdapterAction::IphoneDisconnected });
        assert!(!f.manager.overlay.captures_hid());
        assert!(f.manager.overlay.session_screen_state().is_none());
        // Answer the disconnect's ModesChanged so the phone drain completes.
        let deadline = tokio::time::Instant::now() + LIMIT;
        while f.manager.pending_phone_drain.is_some() || !f.manager.tx_idle() || !f.manager.tx_queue.is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "phone drain deadline");
            if let Some(req) = next_car_request(&mut f, Duration::from_millis(5)).await {
                panic!("unexpected car request after disconnect: {:?}", req.command);
            }
        }

        // Reconnect: no session state carries over to the new phone.
        let next = connect(&mut f).await;
        assert!(!f.manager.overlay.captures_hid());
        assert!(f.manager.overlay.session_screen_state().is_none());
        car_knob(&mut f, NEXT).await;
        settle(&mut f).await;
        assert!(next.take().contains(&ToPhone::Command(CommandType::HidSendReport)));
    }

    const TOUCH_DOWN: [u8; 5] = [1, 0x10, 0x01, 0x20, 0x01];
    const TOUCH_UP: [u8; 5] = [0, 0x10, 0x01, 0x20, 0x01];

    #[tokio::test]
    async fn takeover_during_a_forwarded_touch_sends_the_phone_a_clean_release() {
        let mut f = fixture().await;
        enable_touch_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        phone.take();
        car_report(&mut f, "touch", &TOUCH_DOWN).await;
        settle(&mut f).await;
        assert_eq!(phone.take_hids(), vec![("touch".to_string(), TOUCH_DOWN.to_vec())]);

        let rx = phone_command(&mut f, &phone, request_ui(None));
        assert_eq!(timeout(LIMIT, rx).await.unwrap().unwrap().status, HttpStatus::Ok);
        assert!(f.manager.overlay.captures_hid());
        // Same point, contact bit cleared, exactly once.
        assert_eq!(phone.take_hids(), vec![("touch".to_string(), TOUCH_UP.to_vec())]);
        // The car's own release is swallowed by the session and adds nothing.
        car_report(&mut f, "touch", &TOUCH_UP).await;
        settle(&mut f).await;
        assert_eq!(phone.take_hids(), vec![]);
        // A repeated RequestUI does not release again.
        let again = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, again).await.unwrap().unwrap();
        assert_eq!(phone.take_hids(), vec![]);
    }

    #[tokio::test]
    async fn takeover_after_a_completed_touch_sends_no_release() {
        let mut f = fixture().await;
        enable_touch_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        car_report(&mut f, "touch", &TOUCH_DOWN).await;
        car_report(&mut f, "touch", &TOUCH_UP).await;
        settle(&mut f).await;
        phone.take_hids();
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        assert!(f.manager.overlay.captures_hid());
        assert_eq!(phone.take_hids(), vec![]);
    }

    /// A five-byte report with bit 0 set is not proof of a touch screen. Only the
    /// negotiated touch device is tracked, and only it is ever sent a release.
    async fn foreign_five_byte_report_is_not_a_contact(negotiate: fn(&mut Fixture), foreign: &str) {
        let mut f = fixture().await;
        negotiate(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        phone.take();
        car_report(&mut f, foreign, &TOUCH_DOWN).await;
        settle(&mut f).await;
        // Still forwarded to the phone untouched.
        assert_eq!(phone.take_hids(), vec![(foreign.to_string(), TOUCH_DOWN.to_vec())]);
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        assert!(f.manager.overlay.captures_hid());
        assert_eq!(phone.take_hids(), vec![]);
    }

    #[tokio::test]
    async fn foreign_five_byte_report_on_another_device_is_not_released() {
        foreign_five_byte_report_is_not_a_contact(enable_touch_dashboard, "other").await;
    }

    #[tokio::test]
    async fn five_byte_report_is_not_released_when_the_negotiated_device_is_a_knob() {
        foreign_five_byte_report_is_not_a_contact(enable_dashboard, "touch").await;
    }

    #[tokio::test]
    async fn foreign_report_does_not_end_or_replace_the_touch_contact() {
        let mut f = fixture().await;
        enable_touch_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        car_report(&mut f, "touch", &TOUCH_DOWN).await;
        car_report(&mut f, "other", &[1, 0, 0, 0, 0]).await;
        car_report(&mut f, "other", &[0, 0, 0, 0, 0]).await;
        settle(&mut f).await;
        phone.take_hids();
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        assert_eq!(phone.take_hids(), vec![("touch".to_string(), TOUCH_UP.to_vec())]);
    }

    #[test]
    fn contact_tracking_follows_only_touch_reports_per_device() {
        let mut c = None;
        CarManager::track_phone_contact(&mut c, "touch", &TOUCH_DOWN);
        assert_eq!(c, Some(("touch".to_string(), TOUCH_DOWN)));
        // Other devices and non-touch reports do not clear or replace it.
        CarManager::track_phone_contact(&mut c, "other", &TOUCH_UP);
        CarManager::track_phone_contact(&mut c, "knob", &[0, 0]);
        CarManager::track_phone_contact(&mut c, "knob", &[1, 0]);
        assert_eq!(c, Some(("touch".to_string(), TOUCH_DOWN)));
        CarManager::track_phone_contact(&mut c, "touch", &TOUCH_UP);
        assert_eq!(c, None);
    }

    /// Opens the session home, leaves through Back to car and holds the car's
    /// reply so the 10 s command timeout is the only thing that can end it.
    #[tokio::test]
    async fn back_to_car_with_no_car_response_times_out_like_a_proxied_command() {
        let mut f = fixture().await;
        enable_dashboard(&mut f);
        let _screen = normal_screen(&mut f).await;
        let phone = connect(&mut f).await;
        let rx = phone_command(&mut f, &phone, request_ui(None));
        timeout(LIMIT, rx).await.unwrap().unwrap();
        present(&mut f).await;
        assert!(press(&mut f, NEXT).await.is_none());
        present(&mut f).await;
        let held = match press(&mut f, SELECT).await {
            Some(req) => req,
            None => expect_request_ui_none(&mut f).await,
        };
        // Keep `held.reply` alive and unanswered: the car never responds.
        let started = tokio::time::Instant::now();
        let err = loop {
            assert!(started.elapsed() < Duration::from_secs(20), "no timeout observed");
            let _ = f.manager.overlay.sleep().now_or_never();
            match f.manager.reconcile().await {
                Err(e) => break e,
                Ok(_) => {}
            }
            if f.manager.tx_idle()
                && let Some(task) = f.manager.tx_queue.pop_front()
            {
                f.manager.tx_current.replace(LazyAsync::new(move || task));
            }
            let _ = f.manager.tx_current.sleep().now_or_never();
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(started.elapsed() >= Duration::from_secs(9), "failed before the 10 s timeout: {:?}", started.elapsed());
        assert!(
            matches!(err, CarManagerError::CarFailedToRespond(_)),
            "expected CarFailedToRespond, got {err:?}"
        );
        // The phone was sent nothing for it, and the car was asked exactly once.
        assert!(phone.take().iter().all(|e| *e == ToPhone::Keyframe));
        drop(held);
    }

    use crate::airplay::{IdleClip, test_clip};
    use crate::ui::UiState;

    const PICTURES: usize = 24;
    const CHACHA_TAG: usize = 16;

    /// Wire sizes of the video packets the head unit received, in order.
    fn watch_video(mut screen: TcpStream) -> Arc<Mutex<Vec<usize>>> {
        use tokio::io::AsyncReadExt;
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let seen = sizes.clone();
        tokio::spawn(async move {
            let mut header = [0; 128];
            while screen.read_exact(&mut header).await.is_ok() {
                let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
                let mut body = vec![0; size];
                if screen.read_exact(&mut body).await.is_err() {
                    break;
                }
                if header[4] == 0 {
                    seen.lock().unwrap().push(size);
                }
            }
        });
        sizes
    }

    fn clip_sizes(pictures: usize) -> Vec<usize> {
        let clip = IdleClip::parse(&test_clip::stream(pictures)).unwrap();
        (0..clip.len())
            .map(|i| clip.frame(i, Instant::now(), Duration::ZERO).unwrap().data.len() + CHACHA_TAG)
            .collect()
    }

    async fn run_for(f: &mut Fixture, window: Duration) {
        if let Some(req) = next_car_request(f, window).await {
            panic!("unexpected car request {:?}", req.command);
        }
    }

    /// Input only acts on a page that is visible.
    async fn visible(f: &mut Fixture) {
        let deadline = tokio::time::Instant::now() + LIMIT * 5;
        loop {
            run_for(f, Duration::from_millis(30)).await;
            if f.manager.overlay.static_visible() {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "page never shown");
        }
    }

    async fn step(f: &mut Fixture, report: [u8; 2]) {
        visible(f).await;
        assert!(press(f, report).await.is_none());
    }

    struct Preview {
        f: Fixture,
        video: Arc<Mutex<Vec<usize>>>,
    }

    impl Preview {
        /// Dashboard on its About page, over a real normal screen.
        async fn about(enabled: bool) -> Self {
            let mut f = fixture().await;
            enable_dashboard(&mut f);
            if enabled {
                let clip = IdleClip::parse(&test_clip::stream(PICTURES)).unwrap();
                f.manager.overlay.set_idle_clips(vec![std::sync::Arc::new(clip)]);
            }
            let video = watch_video(normal_screen(&mut f).await);
            for report in [NEXT, NEXT, SELECT] {
                step(&mut f, report).await;
            }
            visible(&mut f).await;
            assert!(!f.manager.overlay.preview_playing(), "nothing plays on its own");
            Self { f, video }
        }

        async fn start() -> Self {
            let mut p = Self::about(true).await;
            p.video.lock().unwrap().clear();
            car_knob(&mut p.f, NEUTRAL).await;
            car_knob(&mut p.f, SELECT).await;
            car_knob(&mut p.f, NEUTRAL).await;
            assert!(p.f.manager.overlay.preview_playing());
            run_for(&mut p.f, Duration::from_millis(200)).await;
            assert!(p.f.manager.overlay.preview_playing());
            p
        }

        /// The clip was cut short and the static picture followed it at once.
        async fn assert_handed_back(&mut self) {
            assert!(!self.f.manager.overlay.preview_playing());
            run_for(&mut self.f, Duration::from_millis(200)).await;
            let video = self.video.lock().unwrap().clone();
            let clip = clip_sizes(PICTURES);
            let played = video.iter().zip(&clip).take_while(|(a, b)| a == b).count();
            assert!(played > 0 && played < PICTURES, "{played} of {video:?}");
            assert!(video.len() > played, "no static picture after the clip");
            assert!(video[played..].iter().all(|size| !clip.contains(size)), "{video:?}");
        }
    }

    #[tokio::test]
    async fn idle_preview_plays_once_at_clip_rate_then_restores_the_page() {
        let mut p = Preview::about(true).await;
        p.video.lock().unwrap().clear();
        car_knob(&mut p.f, NEUTRAL).await;
        let started = Instant::now();
        car_knob(&mut p.f, SELECT).await;
        car_knob(&mut p.f, NEUTRAL).await;
        assert!(p.f.manager.overlay.preview_playing());
        while p.f.manager.overlay.preview_playing() {
            assert!(started.elapsed() < LIMIT * 2, "preview never ended");
            run_for(&mut p.f, Duration::from_millis(5)).await;
        }
        assert!(started.elapsed() >= IdleClip::offset(PICTURES), "{:?}", started.elapsed());
        run_for(&mut p.f, Duration::from_millis(700)).await;
        assert!(!p.f.manager.overlay.preview_playing(), "one-shot");
        let video = p.video.lock().unwrap().clone();
        let clip = clip_sizes(PICTURES);
        assert_eq!(video[..PICTURES], clip[..], "every picture once, in order");
        assert!(video.len() > PICTURES);
        assert!(video[PICTURES..].iter().all(|size| !clip.contains(size)), "{video:?}");
    }

    #[tokio::test]
    async fn idle_preview_is_off_without_clips() {
        let mut p = Preview::about(false).await;
        p.video.lock().unwrap().clear();
        step(&mut p.f, SELECT).await;
        assert!(!p.f.manager.overlay.preview_playing());
        let clip = clip_sizes(PICTURES);
        assert!(p.video.lock().unwrap().iter().all(|size| !clip.contains(size)));
    }

    #[tokio::test]
    async fn idle_preview_stops_on_input_and_the_input_does_nothing_else() {
        let mut p = Preview::start().await;
        // Select would start a preview again if it reached the page.
        car_knob(&mut p.f, SELECT).await;
        p.assert_handed_back().await;
        assert!(matches!(p.f.manager.overlay.overlay_state(), Some(UiState::NativeDashboard(_))));
        // Controls work normally afterwards.
        step(&mut p.f, SELECT).await;
        assert!(p.f.manager.overlay.preview_playing());
    }

    #[tokio::test]
    async fn idle_preview_stops_when_a_phone_arrives() {
        let mut p = Preview::start().await;
        let _phone = connect(&mut p.f).await;
        assert!(!p.f.manager.overlay.preview_playing());
    }

    #[tokio::test]
    async fn idle_preview_stops_for_car_requests() {
        let mut p = Preview::start().await;
        let (queue, drain) = CommandQueue::new();
        let run = tokio::spawn(async move { queue.run(Command::ForceKeyFrame(Default::default())).await });
        let pending = timeout(LIMIT, async {
            loop {
                if let Some(pending) = drain.pop() {
                    return pending;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        p.f.manager.dispatch_car_command(pending).await;
        run.await.unwrap().unwrap();
        p.assert_handed_back().await;
    }

    #[tokio::test]
    async fn idle_preview_stops_for_connecting_phones_and_lost_screen_ownership() {
        use crate::ui::native_dashboard::presentation::PhoneState;
        let mut p = Preview::start().await;
        p.f.manager.overlay.reconcile(true, Some(PhoneState::Connecting)).await;
        p.assert_handed_back().await;

        let mut p = Preview::start().await;
        p.f.manager.overlay.reconcile(false, None).await;
        assert!(!p.f.manager.overlay.preview_playing());
    }

    #[tokio::test]
    async fn production_split_backend_is_registered_at_session_start() {
        let f = fixture().await;
        assert_eq!(
            f.manager.overlay.split_backend_capabilities(),
            Some(crate::split_screen::SplitBackendCapabilities::default()),
            "production startup must attach the honest runtime split backend, not None"
        );
    }

    #[tokio::test]
    async fn idle_preview_yields_to_a_mirror_reservation() {
        let mut p = Preview::start().await;
        let (_source, admission, _publisher) = source().await;
        let mut port = p.f.manager.attach_airplay_owner().unwrap();
        let _reply = port.try_admit(admission).unwrap();
        let deadline = tokio::time::Instant::now() + LIMIT;
        while p.f.manager.overlay.normal_screen_allowed() {
            assert!(tokio::time::Instant::now() < deadline, "never reserved");
            tick(&mut p.f.manager).await;
        }
        assert!(!p.f.manager.overlay.preview_playing());
    }
}
