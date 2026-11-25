//! Actual CatPlay RTSP transmitter and receiver codecs over loopback.
//! Mock head unit only; no live device or discovery.
#[cfg(test)]
pub(crate) mod tests {
    use async_trait::async_trait;
    use catplay_carplay::{
        carplay_tx::{AirPlayRtspClient, AirPlayTransmitterBootstrapStreams, AirPlayTransmitterImpl},
        cipher::AirPlayStreamEncryption,
        clock::{MediaClock, TimingServer},
        msg::{
            Display, InfoMessageResponse, Setup, SetupResponse, StreamDescription, StreamDescriptionResponse, StreamType, TeardownPayload,
        },
        rtsp_frame::{HttpStatus, RtspError, RtspMethod, RtspResult},
        rtsp_session::{
            RtspReceiver, RtspReceiverCallback, RtspReceiverEvent, RtspReceiverEventResult, RtspTransmitter, RtspTransmitterCallback,
            RtspTransmitterEvent,
        },
    };
    use catplay_hap::HomekitStorageFile;
    use catplay_tokio::TcpHelper;
    use catplay_util::{AsyncShutdown, EventReconciler, EventSink, EventSleeper};
    use std::time::Duration;
    use tokio::{
        net::TcpListener,
        sync::{mpsc, oneshot},
        time::timeout,
    };

    const LIMIT: Duration = Duration::from_secs(2);
    struct ClientInit(Option<oneshot::Sender<AirPlayRtspClient>>);
    impl AsyncShutdown for ClientInit {}
    impl EventSleeper for ClientInit {}
    impl EventReconciler for ClientInit {
        type Error = RtspError;
    }
    #[async_trait]
    impl EventSink<RtspTransmitterEvent, ()> for ClientInit {
        async fn on_event<'a>(&mut self, e: RtspTransmitterEvent) {
            if let RtspTransmitterEvent::Init { queue, handle } = e {
                let client = AirPlayRtspClient::new(queue, handle, HomekitStorageFile::memory(), None).with_timeout(LIMIT);
                let _ = self.0.take().unwrap().send(client);
            }
        }
    }
    impl RtspTransmitterCallback for ClientInit {}

    pub(crate) struct Request {
        method: RtspMethod,
        setup: Option<Setup>,
        pub(crate) teardown: Option<TeardownPayload>,
        pub(crate) answer: oneshot::Sender<RtspResult<Option<SetupResponse>>>,
    }
    struct MockCar(mpsc::Sender<Request>);
    impl AsyncShutdown for MockCar {}
    impl EventSleeper for MockCar {}
    impl EventReconciler for MockCar {
        type Error = RtspError;
    }
    #[async_trait]
    impl EventSink<RtspReceiverEvent<'_>, RtspReceiverEventResult> for MockCar {
        async fn on_event<'a>(&mut self, e: RtspReceiverEvent<'a>) -> RtspReceiverEventResult {
            if let RtspReceiverEvent::Request { request, response } = e {
                let (answer, rx) = oneshot::channel();
                let request = Request {
                    method: request.method,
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
                    answer,
                };
                self.0.send(request).await.unwrap();
                match rx.await.unwrap_or(Err(RtspError::Closed)) {
                    Ok(Some(setup)) => {
                        response.set_plist(setup).unwrap();
                    }
                    Ok(None) => {}
                    Err(err) => return RtspReceiverEventResult::new(Err(err)),
                }
            }
            RtspReceiverEventResult::ready()
        }
    }
    impl RtspReceiverCallback for MockCar {}
    pub(crate) struct Fixture {
        pub(crate) tx: AirPlayTransmitterImpl,
        pub(crate) requests: mpsc::Receiver<Request>,
        _client: TcpHelper<RtspTransmitter<ClientInit>>,
        _car: TcpHelper<RtspReceiver<MockCar>>,
    }
    pub(crate) async fn fixture() -> Fixture {
        let (requests, rx) = mpsc::channel(4);
        let (car, addr) = TcpHelper::accept_once("127.0.0.1:0", RtspReceiver::new(MockCar(requests))).unwrap();
        let (init, ready) = oneshot::channel();
        let control = TcpHelper::connect_timeout(addr, LIMIT, RtspTransmitter::new(ClientInit(Some(init)))).unwrap();
        let client = timeout(LIMIT, ready).await.unwrap().unwrap();
        let (_, clock) = TimingServer::new();
        assert!(!clock.is_synchronized(), "sender local clock deliberately not remote-synchronized");
        let info = InfoMessageResponse {
            displays: vec![Display {
                uuid: "fixture".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let tx = AirPlayTransmitterImpl::new(AirPlayTransmitterBootstrapStreams {
            peer_ip: addr,
            bind_ip: "127.0.0.1:0".parse().unwrap(),
            client: Some(client),
            info: Some(info),
            media_clock: Some(clock),
            cipher: AirPlayStreamEncryption::ChaCha { shared_secret: [7; 32] },
            ..Default::default()
        });
        Fixture {
            tx,
            requests: rx,
            _client: control,
            _car: car,
        }
    }
    pub(crate) async fn request(rx: &mut mpsc::Receiver<Request>, method: RtspMethod) -> Request {
        let req = timeout(LIMIT, rx.recv()).await.unwrap().unwrap();
        assert_eq!(req.method, method);
        req
    }
    pub(crate) fn accept_setup(req: Request, port: u16) -> u64 {
        let setup = req.setup.unwrap();
        let [StreamDescription::Screen(screen)] = setup.streams.as_slice() else {
            panic!("expected main screen");
        };
        assert_ne!(screen.stream_connection_id, 0);
        assert_eq!(screen.uuid.as_deref(), Some("fixture"));
        req.answer
            .send(Ok(Some(SetupResponse {
                streams: vec![StreamDescriptionResponse::new_screen(StreamType::Screen, port)],
            })))
            .unwrap();
        screen.stream_connection_id
    }

    #[tokio::test]
    async fn actual_exclusive_setup_release_and_cancelled_drain_resumes_one_teardown() {
        let mut f = fixture().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let setup = async {
            accept_setup(request(&mut f.requests, RtspMethod::Setup).await, port);
            timeout(LIMIT, listener.accept()).await.unwrap().unwrap().0
        };
        let (transport, mut car_socket) = tokio::join!(f.tx.do_setup_exclusive_screen(Duration::from_millis(75)), setup);
        let transport = transport.unwrap();
        assert!(!transport.clock.is_synchronized());
        assert!(matches!(
            f.tx.do_setup_exclusive_screen(Duration::from_millis(75))
                .await,
            Err(RtspError::StreamConflict(StreamType::Screen))
        ));
        assert!(matches!(
            f.tx.do_setup_video(StreamType::Screen, Duration::from_millis(25), None)
                .await,
            Err(RtspError::StreamConflict(StreamType::Screen))
        ));
        drop(transport);
        use tokio::io::AsyncReadExt;
        assert_eq!(
            timeout(LIMIT, car_socket.read(&mut [0; 1]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let mut drain = Box::pin(f.tx.drain_teardown_queue());
        let req = tokio::select! {
            r=request(&mut f.requests,RtspMethod::Teardown)=>r,
            _=&mut drain=>panic!("drain completed before response"),
        };
        let teardown = req.teardown.as_ref().unwrap();
        assert_eq!(teardown.streams.len(), 1);
        assert_eq!(teardown.streams[0].stream_type, StreamType::Screen);
        assert_eq!(teardown.streams[0].uuid.as_deref(), Some("fixture"));
        drop(drain); // cancellation after real RTSP request reached peer
        req.answer.send(Ok(None)).unwrap();
        timeout(LIMIT, f.tx.drain_teardown_queue())
            .await
            .unwrap()
            .unwrap();
        assert!(f.requests.try_recv().is_err());
        assert!(f.tx.is_idle().await);
    }

    #[tokio::test]
    async fn cancelled_setup_reservation_cleans_up_late_response() {
        let mut f = fixture().await;
        let mut setup = Box::pin(f.tx.do_setup_exclusive_screen(Duration::from_millis(75)));
        let req = tokio::select! {
            r=request(&mut f.requests,RtspMethod::Setup)=>r,
            _=&mut setup=>panic!("setup completed before response"),
        };
        drop(setup);
        // Actual SETUP may have allocated a stream remotely. The late
        // response cannot activate it. Drain must explicitly TEARDOWN.
        accept_setup(req, 12345);
        let (result, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            let req = request(&mut f.requests, RtspMethod::Teardown).await;
            req.answer.send(Ok(None)).unwrap();
        });
        result.unwrap();
        assert!(f.tx.is_idle().await);
        assert!(f.requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejected_setup_then_failed_teardown_retains_reservation() {
        let mut f = fixture().await;
        let (result, ()) = tokio::join!(f.tx.do_setup_exclusive_screen(Duration::from_millis(75)), async {
            let req = request(&mut f.requests, RtspMethod::Setup).await;
            req.answer
                .send(Ok(Some(SetupResponse { streams: vec![] })))
                .unwrap();
        });
        assert!(result.is_err());
        let (result, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            let req = request(&mut f.requests, RtspMethod::Teardown).await;
            req.answer
                .send(Err(RtspError::Code(HttpStatus::BadRequest)))
                .unwrap();
        });
        assert!(result.is_err());
        assert!(f.tx.drain_teardown_queue().await.is_err());
        assert!(
            f.tx.do_setup_exclusive_screen(Duration::from_millis(75))
                .await
                .is_err()
        );
        assert!(f.requests.try_recv().is_err(), "no blind retry after rejection");
    }
    pub(crate) fn accept_audio(req: Request, data: u16, control: u16, wrong_id: bool) -> u64 {
        use catplay_carplay::msg::AudioFormat;
        let setup = req.setup.unwrap();
        let [StreamDescription::Audio(audio)] = setup.streams.as_slice() else {
            panic!("expected exclusive PCM setup");
        };
        assert_eq!(audio.stream_type, StreamType::MainAudio);
        assert_eq!(audio.audio_format, AudioFormat::PCM_48000_STEREO);
        assert!(audio.control_port.is_some_and(|p| p != 0));
        assert!(!audio.input);
        let id = audio.stream_connection_id;
        assert_ne!(id, 0);
        req.answer
            .send(Ok(Some(SetupResponse {
                streams: vec![StreamDescriptionResponse::new_audio(
                    StreamType::MainAudio,
                    if wrong_id { id ^ 1 } else { id },
                    data,
                    control,
                    false,
                    false,
                )],
            })))
            .unwrap();
        id
    }
    #[tokio::test]
    async fn exclusive_audio_real_negotiation_cipher_and_release() {
        use crate::airplay::{AudioHandoff, Authority, AuthorityPublisher, Eligibility, PcmFormat};
        use crate::airplay_audio_output::{CarAudioAnchor, NativeAudioOutput};
        use catplay_carplay::{
            msg::AudioFormat,
            rtp::{AsRtpPacket, RtpChaChaDecoder},
        };
        use std::time::Instant;
        let mut f = fixture().await;
        let data = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let control = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (transport, id) = tokio::join!(
            f.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75)),
            async {
                accept_audio(
                    request(&mut f.requests, RtspMethod::Setup).await,
                    data.local_addr().unwrap().port(),
                    control.local_addr().unwrap().port(),
                    false,
                )
            }
        );
        let transport = transport.unwrap();
        assert_eq!(transport.response().stream_connection_id, id);
        assert!(!f.tx.is_idle().await);
        assert!(matches!(
            f.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75))
                .await,
            Err(RtspError::StreamConflict(StreamType::MainAudio))
        ));
        let now = Instant::now();
        let (mut auth, reader) = AuthorityPublisher::new(
            Authority {
                epoch: 5,
                observed_at: now,
                eligibility: Eligibility::Eligible,
            },
            now,
        )
        .unwrap();
        let mut q = AudioHandoff::new(
            PcmFormat { rate: 48000, channels: 2 },
            reader.clone(),
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        let mut output = NativeAudioOutput::from_transport(
            transport,
            CarAudioAnchor { pts: now, sample_time: 42 },
            reader,
            now,
            Duration::from_millis(75),
        )
        .unwrap();
        q.push(now, vec![32767, -32768], now).unwrap();
        assert!(
            q.deliver_due(Instant::now(), |epoch, p| output.write(epoch, p))
                .unwrap()
        );
        let mut packet = [0; 1500];
        let n = timeout(LIMIT, data.recv(&mut packet))
            .await
            .unwrap()
            .unwrap();
        let mut cipher = RtpChaChaDecoder::new([7; 32], id, true);
        let decoded = cipher.decode_rtp_payload(&mut packet[..n]).unwrap();
        assert_eq!(decoded.header().timestamp, 42);
        assert_eq!(decoded.payload(), &[0x7f, 0xff, 0x80, 0]);
        auth.revoke();
        assert!(output.tick(Instant::now()).is_err());
        let (result, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            let req = request(&mut f.requests, RtspMethod::Teardown).await;
            let teardown = req.teardown.as_ref().unwrap();
            assert_eq!(teardown.streams.len(), 1);
            assert_eq!(teardown.streams[0].stream_type, StreamType::MainAudio);
            req.answer.send(Ok(None)).unwrap();
        });
        result.unwrap();
        assert!(f.tx.is_idle().await);
    }
    #[tokio::test]
    async fn exclusive_audio_rejected_id_retains_cleanup_reservation() {
        use catplay_carplay::msg::AudioFormat;
        let mut f = fixture().await;
        let (transport, _) = tokio::join!(
            f.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75)),
            async { accept_audio(request(&mut f.requests, RtspMethod::Setup).await, 12345, 12346, true) }
        );
        assert!(transport.is_err());
        assert!(!f.tx.is_idle().await);
        let (result, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            let req = request(&mut f.requests, RtspMethod::Teardown).await;
            req.answer.send(Ok(None)).unwrap();
        });
        result.unwrap();
        assert!(f.tx.is_idle().await);
    }
    #[tokio::test]
    async fn exclusive_audio_cancelled_setup_late_response_drains_once() {
        use catplay_carplay::msg::AudioFormat;
        let mut f = fixture().await;
        let mut setup = Box::pin(f.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75)));
        let req = tokio::select! {
            r=request(&mut f.requests,RtspMethod::Setup)=>r,
            _=&mut setup=>panic!("setup completed before response"),
        };
        drop(setup);
        accept_audio(req, 12345, 12346, false);
        let mut drain = Box::pin(f.tx.drain_teardown_queue());
        let req = tokio::select! {
            r=request(&mut f.requests,RtspMethod::Teardown)=>r,
            _=&mut drain=>panic!("drain completed before response"),
        };
        drop(drain);
        req.answer.send(Ok(None)).unwrap();
        timeout(LIMIT, f.tx.drain_teardown_queue())
            .await
            .unwrap()
            .unwrap();
        assert!(f.tx.is_idle().await);
        assert!(f.requests.try_recv().is_err());
    }
    #[tokio::test]
    async fn exclusive_av_denied_before_dispatch_does_not_issue_setup() {
        use catplay_carplay::msg::AudioFormat;
        let mut f = fixture().await;
        let result =
            f.tx.do_setup_exclusive_av(Duration::from_millis(75), Some(AudioFormat::PCM_48000_STEREO), Box::new(|| false))
                .await;
        assert!(matches!(result, Err(RtspError::Closed)));
        assert!(f.tx.is_idle().await);
        assert!(f.requests.try_recv().is_err());
    }
    #[tokio::test]
    async fn exclusive_av_revoked_during_screen_setup_does_not_start_audio() {
        use catplay_carplay::msg::AudioFormat;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let mut f = fixture().await;
        let active = Arc::new(AtomicBool::new(true));
        let guard = active.clone();
        let (result, ()) = tokio::join!(
            f.tx.do_setup_exclusive_av(
                Duration::from_millis(75),
                Some(AudioFormat::PCM_48000_STEREO),
                Box::new(move || guard.load(Ordering::Acquire))
            ),
            async {
                let req = request(&mut f.requests, RtspMethod::Setup).await;
                active.store(false, Ordering::Release);
                accept_setup(req, 12345);
            }
        );
        assert!(matches!(result, Err(RtspError::Closed)));
        assert!(!f.tx.is_idle().await);
        let (drained, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            let req = request(&mut f.requests, RtspMethod::Teardown).await;
            assert_eq!(req.teardown.as_ref().unwrap().streams[0].stream_type, StreamType::Screen);
            req.answer.send(Ok(None)).unwrap();
        });
        drained.unwrap();
        assert!(f.tx.is_idle().await);
        assert!(f.requests.try_recv().is_err());
    }
    #[tokio::test]
    async fn exclusive_av_revoked_during_audio_setup_releases_both() {
        use catplay_carplay::msg::AudioFormat;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use tokio::io::AsyncReadExt;
        let mut f = fixture().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let active = Arc::new(AtomicBool::new(true));
        let guard = active.clone();
        let (result, mut car_screen) = tokio::join!(
            f.tx.do_setup_exclusive_av(
                Duration::from_millis(75),
                Some(AudioFormat::PCM_48000_STEREO),
                Box::new(move || guard.load(Ordering::Acquire))
            ),
            async {
                accept_setup(
                    request(&mut f.requests, RtspMethod::Setup).await,
                    listener.local_addr().unwrap().port(),
                );
                let socket = timeout(LIMIT, listener.accept()).await.unwrap().unwrap().0;
                let req = request(&mut f.requests, RtspMethod::Setup).await;
                active.store(false, Ordering::Release);
                accept_audio(req, 12345, 12346, false);
                socket
            }
        );
        assert!(matches!(result, Err(RtspError::Closed)));
        assert_eq!(
            timeout(LIMIT, car_screen.read(&mut [0; 1]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(!f.tx.is_idle().await);
        let (drained, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            for expected in [StreamType::Screen, StreamType::MainAudio] {
                let req = request(&mut f.requests, RtspMethod::Teardown).await;
                assert_eq!(req.teardown.as_ref().unwrap().streams[0].stream_type, expected);
                req.answer.send(Ok(None)).unwrap();
            }
        });
        drained.unwrap();
        assert!(f.tx.is_idle().await);
        assert!(f.requests.try_recv().is_err());
    }
    #[tokio::test]
    async fn transmitter_proxy_closed_returns_cached_error_to_late_subscribers() {
        use catplay_carplay::{
            carplay_tx::{AirPlayTransmitter, AirPlayTransmitterProxy},
            events::CommandQueue,
        };
        let mut f = fixture().await;
        let (_command_queue, drain) = CommandQueue::new();
        f.tx.raw_streams().cmd_drain = Some(drain);
        let proxy = AirPlayTransmitterProxy::new(f.tx);
        proxy.shutdown().await;
        for _ in 0..2 {
            let result = timeout(Duration::from_millis(100), proxy.closed()).await;
            assert!(
                matches!(
                    result,
                    Ok(catplay_carplay::carplay_tx::AirPlayTransmitterSessionError::Disconnected(
                        RtspError::Closed
                    ))
                ),
                "closed watcher must return its cached error"
            );
        }
    }
    #[tokio::test]
    async fn exclusive_audio_rejects_invalid_rtp_header_and_releases_reservation() {
        use catplay_carplay::{msg::AudioFormat, rtp::RtpHeader};
        let mut f = fixture().await;
        let data = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let control = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (transport, _) = tokio::join!(
            f.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75)),
            async {
                accept_audio(
                    request(&mut f.requests, RtspMethod::Setup).await,
                    data.local_addr().unwrap().port(),
                    control.local_addr().unwrap().port(),
                    false,
                )
            }
        );
        let (mut lease, format, _) = transport.unwrap().into_parts();
        assert_eq!(format, AudioFormat::PCM_48000_STEREO);
        let mut buf = [0; 64];
        let header = RtpHeader {
            version: 2,
            padding: false,
            extension: true,
            csrc_count: 0,
            marker: false,
            payload_type: StreamType::MainAudio as u8,
            sequence_number: 0,
            timestamp: 1,
            ssrc: 0,
        };
        assert!(
            lease
                .send_pcm(&mut buf, 4, &header, || panic!("invalid packet before write guard"))
                .is_err()
        );
        assert!(!lease.is_live());
        assert_eq!(data.try_recv(&mut buf).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        let (result, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            let req = request(&mut f.requests, RtspMethod::Teardown).await;
            assert_eq!(req.teardown.as_ref().unwrap().streams[0].stream_type, StreamType::MainAudio);
            req.answer.send(Ok(None)).unwrap();
        });
        result.unwrap();
        assert!(f.tx.is_idle().await);
    }
    #[tokio::test]
    async fn exclusive_audio_rejects_aliased_peer_ports() {
        use catplay_carplay::msg::AudioFormat;
        let mut f = fixture().await;
        let (transport, _) = tokio::join!(
            f.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75)),
            async { accept_audio(request(&mut f.requests, RtspMethod::Setup).await, 12345, 12345, false) }
        );
        assert!(transport.is_err());
        assert!(!f.tx.is_idle().await);
        let (result, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            request(&mut f.requests, RtspMethod::Teardown)
                .await
                .answer
                .send(Ok(None))
                .unwrap();
        });
        result.unwrap();
        assert!(f.tx.is_idle().await);
    }
    #[tokio::test]
    async fn exclusive_audio_cannot_match_screen_from_another_car_session() {
        use catplay_carplay::msg::AudioFormat;
        let mut a = fixture().await;
        let mut b = fixture().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (screen, _car_screen) = tokio::join!(a.tx.do_setup_exclusive_screen(Duration::from_millis(75)), async {
            accept_setup(
                request(&mut a.requests, RtspMethod::Setup).await,
                listener.local_addr().unwrap().port(),
            );
            timeout(LIMIT, listener.accept()).await.unwrap().unwrap().0
        });
        let screen = screen.unwrap();
        let data = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ctrl = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (audio, _) = tokio::join!(
            b.tx.do_setup_exclusive_audio(AudioFormat::PCM_48000_STEREO, Duration::from_millis(75)),
            async {
                accept_audio(
                    request(&mut b.requests, RtspMethod::Setup).await,
                    data.local_addr().unwrap().port(),
                    ctrl.local_addr().unwrap().port(),
                    false,
                )
            }
        );
        let (audio, _, _) = audio.unwrap().into_parts();
        assert!(screen.lease.is_live());
        assert!(audio.is_live());
        assert!(!audio.same_car_session(&screen.lease));
        drop(a.tx);
        assert!(!screen.lease.is_live());
        assert!(audio.is_live());
    }
}
