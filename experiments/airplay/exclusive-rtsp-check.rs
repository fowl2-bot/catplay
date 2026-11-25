//! Actual CatPlay RTSP transmitter and receiver codecs over loopback.
//! Mock head unit only; no live device or discovery.
#[cfg(test)]
mod tests {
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

    struct Request {
        method: RtspMethod,
        setup: Option<Setup>,
        teardown: Option<TeardownPayload>,
        answer: oneshot::Sender<RtspResult<Option<SetupResponse>>>,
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
    struct Fixture {
        tx: AirPlayTransmitterImpl,
        requests: mpsc::Receiver<Request>,
        _client: TcpHelper<RtspTransmitter<ClientInit>>,
        _car: TcpHelper<RtspReceiver<MockCar>>,
    }
    async fn fixture() -> Fixture {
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
    async fn request(rx: &mut mpsc::Receiver<Request>, method: RtspMethod) -> Request {
        let req = timeout(LIMIT, rx.recv()).await.unwrap().unwrap();
        assert_eq!(req.method, method);
        req
    }
    fn accept_setup(req: Request, port: u16) {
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
}
