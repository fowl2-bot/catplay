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
        AudioFormat, AudioType, Display, InitialSetup, Setup, SetupResponse, StreamDescription, StreamDescriptionAudio,
        StreamDescriptionResponse, StreamDescriptionScreen, StreamType, TeardownPayload,
    },
    rtsp_frame::{RtspMethod, RtspRequest},
    rtsp_session::{
        RtspReceiver, RtspReceiverCallback, RtspReceiverEvent, RtspReceiverEventResult, RtspTransmitter, RtspTransmitterCallback,
        RtspTransmitterEvent,
    },
};
use catplay_hap::{HomekitStorage, HomekitStorageFile, pair_verify::PairVerify};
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
