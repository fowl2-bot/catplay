//! Signed PairVerify, restricted RTSP handler and encrypted loopback
//! control-wire fixtures. No advertised service or real device.
#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use catplay_carplay::{
        carplay_rx::{
            AirPlayReceiverHandleRef, AirPlayReceiverProfile, AirPlayReceiverSink,
            sink::{AirPlayReceiver, AirPlayServerShared, VerifiedMirrorOffer},
        },
        msg::{InitialSetup, InitialSetupResponse, Setup, SetupResponse, StreamDescriptionScreen, StreamType},
        rtsp_frame::{HttpStatus, RtspError, RtspMethod, RtspRequest, RtspResponse, RtspResult},
        rtsp_session::RtspReceiverEvent,
    };
    use catplay_hap::{HomekitStorage, HomekitStorageFile, HomekitStorageRef, pair_verify::PairVerify};
    use catplay_util::{AsyncShutdown, EventReconciler, EventSink, EventSleeper};
    use std::time::Duration;
    struct NoLegacySink;
    impl AsyncShutdown for NoLegacySink {}
    impl EventSleeper for NoLegacySink {}
    impl EventReconciler for NoLegacySink {
        type Error = RtspError;
    }
    #[async_trait::async_trait]
    impl AirPlayReceiverSink for NoLegacySink {
        async fn on_info(&mut self, _: &mut catplay_carplay::msg::InfoMessageResponse) {
            panic!("restricted info must not invoke legacy sink");
        }
        fn init(&mut self, _: AirPlayReceiverHandleRef) -> RtspResult<()> {
            panic!("restricted setup must never initialize legacy sink")
        }
    }
    fn public_key(store: &dyn HomekitStorage) -> [u8; 32] {
        let hex = store.public_key_as_hex();
        std::array::from_fn(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
    }
    fn fixture() -> (
        AirPlayReceiver,
        HomekitStorageRef,
        HomekitStorageRef,
        tokio::sync::oneshot::Receiver<VerifiedMirrorOffer>,
    ) {
        let server = HomekitStorageFile::memory();
        let client = HomekitStorageFile::memory();
        server
            .add_paired(client.device_id(), public_key(&*client))
            .unwrap();
        client
            .add_paired(server.device_id(), public_key(&*server))
            .unwrap();
        let (receiver, rx) = make_receiver(server.clone(), client.device_id(), AirPlayServerShared::new());
        (receiver, server, client, rx)
    }
    fn make_receiver(
        server: HomekitStorageRef,
        controller: uuid::Uuid,
        shared: AirPlayServerShared,
    ) -> (AirPlayReceiver, tokio::sync::oneshot::Receiver<VerifiedMirrorOffer>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut receiver = AirPlayReceiver::new(
            "lo",
            "02:00:00:00:00:01".parse().unwrap(),
            server.clone(),
            None,
            shared,
            Box::new(NoLegacySink),
            AirPlayReceiverProfile::AppleTV,
        )
        .with_verified_mirror_offer(controller, tx)
        .unwrap();
        receiver.bind_ip = "127.0.0.1:123".parse().unwrap();
        receiver.peer_ip = "127.0.0.1:456".parse().unwrap();
        (receiver, rx)
    }
    async fn verify(receiver: &mut AirPlayReceiver, client: &dyn HomekitStorage) {
        let (step, m1) = PairVerify::client().unwrap();
        let req = RtspRequest::post("/pair-verify", BytesMut::from(m1.as_slice()));
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        let result = receiver
            .on_event(RtspReceiverEvent::Request {
                request: &req,
                response: &mut resp,
            })
            .await;
        assert!(result.response.is_none());
        let (_, m3) = step.handle(client, &resp.payload).unwrap();
        let req = RtspRequest::post("/pair-verify", BytesMut::from(m3.as_slice()));
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        let result = receiver
            .on_event(RtspReceiverEvent::Request {
                request: &req,
                response: &mut resp,
            })
            .await;
        assert!(result.response.is_none());
        assert!(result.encrypt_after_response.is_some());
        assert_eq!(receiver.pairing.verified_controller(), Some(client.device_id()));
    }
    async fn initial(receiver: &mut AirPlayReceiver, timing_port: u16) -> InitialSetupResponse {
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        req.set_plist(InitialSetup {
            device_id: "fixture".into(),
            model: "fixture".into(),
            name: "fixture".into(),
            os_build_version: "fixture".into(),
            session_uuid: "00000000-0000-0000-0000-000000000001".into(),
            source_version: "fixture".into(),
            timing_port,
            is_screen_mirroring_session: true,
            ..Default::default()
        })
        .unwrap();
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        receiver.process_request(&req, &mut resp).await.unwrap();
        resp.get_plist().unwrap()
    }
    #[tokio::test]
    async fn real_pair_verify_and_restricted_setup_offer_teardown() {
        let (mut receiver, _store, client, offer) = fixture();
        let req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        assert_eq!(receiver.process_request(&req, &mut resp).await, Err(RtspError::NotEncrypted));
        // The failed unverified setup intentionally cancels the single-use
        // offer. Use a fresh receiver for the authorized flow.
        drop(receiver);
        drop(offer);
        let (mut receiver, store, client2, offer) = fixture();
        drop(client);
        verify(&mut receiver, &*client2).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let setup = initial(&mut receiver, timing.local_addr().unwrap().port()).await;
        assert_ne!(setup.timing_port, 0);
        assert_eq!(setup.event_port, 0);
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        req.set_plist(Setup::new(&[StreamDescriptionScreen::new(
            7,
            StreamType::Screen,
            Duration::from_millis(75),
            "fixture",
        )
        .into()]))
            .unwrap();
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        assert_eq!(setup.streams.len(), 1);
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let transport = offer.await.unwrap().accept().await.unwrap();
        let (_, _, trust, _, stream_id, _) = transport.into_parts();
        assert!(trust.valid());
        assert_eq!(stream_id, 7);
        assert!(receiver.process_request(&req, &mut resp).await.is_err());
        let teardown = RtspRequest::new(RtspMethod::Teardown, "rtsp://fixture");
        receiver
            .process_request(&teardown, &mut resp)
            .await
            .unwrap();
        assert!(!trust.valid());
        store.unpair(&client2.device_id()).unwrap();
        drop(receiver);
        assert!(!trust.valid());
    }
    #[tokio::test]
    async fn verified_audio_offer_binds_exact_peer_and_revokes_with_control() {
        use catplay_carplay::{
            carplay_rx::sink::VerifiedAudioOffer,
            msg::{AudioFormat, AudioType, StreamDescriptionAudio},
        };
        let (receiver, _store, client, video) = fixture();
        let (audio_tx, audio_rx) = tokio::sync::oneshot::channel::<VerifiedAudioOffer>();
        let mut receiver = receiver.with_verified_audio_offer(audio_tx).unwrap();
        verify(&mut receiver, &*client).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        initial(&mut receiver, timing.local_addr().unwrap().port()).await;
        let data = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let control = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut desc = StreamDescriptionAudio::new(
            7,
            Duration::from_millis(75),
            StreamType::MainAudio,
            AudioFormat::PCM_48000_STEREO,
            AudioType::Media,
            Some(data.local_addr().unwrap().port()),
            Some(control.local_addr().unwrap().port()),
            false,
            false,
            false,
        );
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        req.set_plist(Setup::new(&[desc.clone().into()])).unwrap();
        assert!(receiver.process_request(&req, &mut resp).await.is_err(), "video first");
        req.set_plist(Setup::new(&[StreamDescriptionScreen::new(
            7,
            StreamType::Screen,
            Duration::from_millis(75),
            "fixture",
        )
        .into()]))
            .unwrap();
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        let _video_socket = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let (_, _, video_trust, _, _, _) = video.await.unwrap().accept().await.unwrap().into_parts();
        req.set_plist(Setup::new(&[desc.clone().into()])).unwrap();
        assert!(
            receiver.process_request(&req, &mut resp).await.is_err(),
            "no cross-stream nonce domain reuse"
        );
        desc.stream_connection_id = 8;
        let port = desc.data_port.take();
        req.set_plist(Setup::new(&[desc.clone().into()])).unwrap();
        assert!(receiver.process_request(&req, &mut resp).await.is_err(), "no unknown data port");
        desc.data_port = port;
        req.set_plist(Setup::new(&[desc.into()])).unwrap();
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        let (rx, ctrl, binding, trust, _secret, id, format, _clock) = audio_rx.await.unwrap().accept().unwrap().into_parts();
        assert_eq!(id, 8);
        assert_eq!(format, AudioFormat::PCM_48000_STEREO);
        assert_eq!(rx.peer_addr().unwrap(), data.local_addr().unwrap());
        assert_eq!(ctrl.peer_addr().unwrap(), control.local_addr().unwrap());
        assert!(binding.matches(rx.local_addr().unwrap(), rx.peer_addr().unwrap()));
        assert_eq!(rx.local_addr().unwrap().port(), setup.streams[0].data_port);
        assert!(trust.valid() && video_trust.valid());
        assert!(trust.same_session(&video_trust));
        assert!(receiver.process_request(&req, &mut resp).await.is_err(), "single offer");
        let teardown = RtspRequest::new(RtspMethod::Teardown, "rtsp://fixture");
        receiver
            .process_request(&teardown, &mut resp)
            .await
            .unwrap();
        assert!(!trust.valid() && !video_trust.valid());
    }
    #[tokio::test]
    async fn verified_combined_av_owner_transfers_pcm_and_closes_both_leases() {
        use crate::airplay::{Authority, AuthorityPublisher, Eligibility, SessionConfig};
        use crate::airplay_adapter::H264Capabilities;
        use crate::airplay_audio::AudioAnchor;
        use crate::airplay_audio_bridge::NativeAudioBridge;
        use crate::airplay_audio_output::{CarAudioAnchor, NativeAudioOutput};
        use crate::airplay_authenticated::AuthenticatedMirrorSocket;
        use crate::airplay_bridge::AuthenticatedMirrorBridge;
        use crate::exclusive_rtsp_check::tests as car;
        use catplay_carplay::{
            carplay_rx::sink::VerifiedAudioOffer,
            clock::{NtpU64, RtcpTimeSyncPacket},
            msg::{AudioFormat, AudioType, StreamDescriptionAudio},
            rtp::{AsRtpPacket, RtpChaChaDecoder, RtpHeader},
        };
        use std::time::Instant;
        use tokio::{
            io::AsyncReadExt,
            net::{TcpListener, UdpSocket},
            time::timeout,
        };
        let limit = Duration::from_secs(2);
        let latency = Duration::from_millis(75);
        // Real car RTSP transactions and both separate negotiated leases.
        let mut f = car::fixture().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let car_data = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let car_ctrl = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (transport, (mut car_screen, screen_id, car_id)) = tokio::join!(
            f.tx.do_setup_exclusive_av(latency, Some(AudioFormat::PCM_48000_STEREO), Box::new(|| true)),
            async {
                let screen_id = car::accept_setup(
                    car::request(&mut f.requests, RtspMethod::Setup).await,
                    listener.local_addr().unwrap().port(),
                );
                let car_screen = timeout(limit, listener.accept()).await.unwrap().unwrap().0;
                let car_id = car::accept_audio(
                    car::request(&mut f.requests, RtspMethod::Setup).await,
                    car_data.local_addr().unwrap().port(),
                    car_ctrl.local_addr().unwrap().port(),
                    false,
                );
                (car_screen, screen_id, car_id)
            }
        );
        let (screen, car_audio) = transport.unwrap();
        let (receiver, _store, client, video_rx) = fixture();
        let (audio_tx, audio_rx) = tokio::sync::oneshot::channel::<VerifiedAudioOffer>();
        let mut receiver = receiver.with_verified_audio_offer(audio_tx).unwrap();
        verify(&mut receiver, &*client).await;
        let secret = receiver.pairing.shared_secret().unwrap();
        let timing = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let timing_port = timing.local_addr().unwrap().port();
        // Use a single sender clock domain for both response and media.
        // The task is fixture-only and bounded by the surrounding timeout.
        let origin = Instant::now();
        let task = tokio::spawn(async move {
            let mut packet = [0; 64];
            loop {
                let (n, peer) = timing.recv_from(&mut packet).await.unwrap();
                let req = RtcpTimeSyncPacket::parse(&packet[..n]).unwrap();
                // Timing replies use the same NTP epoch convention as TimingServer.
                let stamp = NtpU64::from_monotonic_nanos(origin.elapsed().as_nanos() as i128 + 2_208_988_800i128 * 1_000_000_000);
                let r = RtcpTimeSyncPacket::build_response(req.t3, stamp, stamp);
                timing.send_to(&r.serialize(), peer).await.unwrap();
            }
        });
        initial(&mut receiver, timing_port).await;
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        req.set_plist(Setup::new(&[StreamDescriptionScreen::new(
            7,
            StreamType::Screen,
            latency,
            "fixture",
        )
        .into()]))
            .unwrap();
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        let mut phone_screen = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let video = video_rx.await.unwrap().accept().await.unwrap();
        let phone_data = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_ctrl = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let desc = StreamDescriptionAudio::new(
            8,
            latency,
            StreamType::MainAudio,
            AudioFormat::PCM_48000_STEREO,
            AudioType::Media,
            Some(phone_data.local_addr().unwrap().port()),
            Some(phone_ctrl.local_addr().unwrap().port()),
            false,
            false,
            false,
        );
        req.set_plist(Setup::new(&[desc.into()])).unwrap();
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        phone_data
            .connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let audio = audio_rx.await.unwrap().accept().unwrap();
        let deadline = Instant::now() + limit;
        let (stamp, pts) = loop {
            let stamp = NtpU64::from_monotonic_nanos(origin.elapsed().as_nanos() as i128);
            if let Some(pts) = audio.map_source_timestamp(stamp) {
                break (stamp, pts);
            }
            assert!(Instant::now() < deadline, "real timing synchronization did not complete");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let now = Instant::now();
        let auth = Authority {
            epoch: 22,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        };
        let (publisher, reader) = AuthorityPublisher::new(auth, now).unwrap();
        let mut source = AuthenticatedMirrorSocket::from_verified_transport(video, SessionConfig::default(), auth, now).unwrap();
        source.bind_authority_feed(reader.clone()).unwrap();
        let mut owner = AuthenticatedMirrorBridge::from_transport(
            source,
            screen,
            H264Capabilities {
                max_width: 1920,
                max_height: 1080,
                max_level: 42,
                baseline: true,
                main: true,
                high: true,
            },
            latency,
        )
        .unwrap();
        let output =
            NativeAudioOutput::from_transport(car_audio.unwrap(), CarAudioAnchor { pts, sample_time: 300 }, reader, now, latency).unwrap();
        let bridge = NativeAudioBridge::from_verified_transport(
            audio,
            output,
            AudioAnchor {
                rtp_timestamp: 10,
                source_timestamp: stamp,
            },
            42,
            now,
            latency,
        )
        .unwrap();
        owner.attach_audio(bridge).unwrap();
        // Real AVC configuration and IDR, with initial parameter sets
        // repeated inside authenticated media to prove the clear avcC.
        use catplay_carplay::screen::{
            AuthenticatedScreenDecoder, RestrictedScreenEvent, ScreenFrame, ScreenFrameCodec, ScreenFrameHeader, ScreenOpCode,
        };
        use tokio::io::AsyncWriteExt;
        let fixture = include_bytes!("sample.h264");
        let mut offsets: Vec<_> = fixture
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == [0, 0, 0, 1]).then_some(i))
            .collect();
        offsets.push(fixture.len());
        let nals: Vec<_> = offsets
            .windows(2)
            .map(|w| &fixture[w[0] + 4..w[1]])
            .collect();
        let sps = nals.iter().find(|n| n[0] & 31 == 7).unwrap();
        let pps = nals.iter().find(|n| n[0] & 31 == 8).unwrap();
        let mut config = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
        config.extend((sps.len() as u16).to_be_bytes());
        config.extend_from_slice(sps);
        config.push(1);
        config.extend((pps.len() as u16).to_be_bytes());
        config.extend_from_slice(pps);
        let mut picture = Vec::new();
        let mut idr = Vec::new();
        for nal in [sps, pps] {
            picture.extend((nal.len() as u32).to_be_bytes());
            picture.extend_from_slice(nal);
        }
        for nal in nals.iter().filter(|n| n[0] & 31 == 5) {
            idr.extend((nal.len() as u32).to_be_bytes());
            idr.extend_from_slice(nal);
        }
        picture.extend_from_slice(&idr);
        let mut video_sender = ScreenFrameCodec::chacha(secret, 7, false);
        let mut wire = BytesMut::new();
        video_sender
            .encode(
                ScreenFrame::new(
                    ScreenFrameHeader {
                        opcode: ScreenOpCode::VideoConfig,
                        ..Default::default()
                    },
                    BytesMut::from(config.as_slice()),
                ),
                &mut wire,
            )
            .unwrap();
        let mut header = ScreenFrameHeader {
            opcode: ScreenOpCode::VideoFrame,
            ..Default::default()
        };
        header.params[0] = catplay_carplay::screen::Value64::from_u64(stamp.0);
        video_sender
            .encode(ScreenFrame::new(header, BytesMut::from(picture.as_slice())), &mut wire)
            .unwrap();
        phone_screen.write_all(&wire).await.unwrap();

        let mut sender = RtpChaChaDecoder::new(secret, 8, false);
        let mut buf = [0; 1500];
        buf[12..16].copy_from_slice(&[0x7f, 0xff, 0x80, 0]);
        let bytes = sender
            .encode_rtp_payload_in_place(
                &mut buf,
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
        phone_data.send(bytes).await.unwrap();
        let deadline = now + Duration::from_millis(60);
        let mut packet = [0; 1500];
        let mut video_complete = false;
        let mut audio_len = None;
        let n = loop {
            if matches!(owner.poll().unwrap().output, crate::airplay::WriteProgress::Complete(_)) {
                video_complete = true;
            }
            if audio_len.is_none() {
                match car_data.try_recv(&mut packet) {
                    Ok(n) => {
                        audio_len = Some(n);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("{e}"),
                }
            }
            if video_complete && let Some(n) = audio_len {
                break n;
            }
            assert!(Instant::now() < deadline);
            tokio::task::yield_now().await;
        };
        let mut decoder = RtpChaChaDecoder::new([7; 32], car_id, true);
        let decoded = decoder.decode_rtp_payload(&mut packet[..n]).unwrap();
        assert_eq!(decoded.header().timestamp, 300);
        assert_eq!(decoded.payload(), &[0x7f, 0xff, 0x80, 0]);
        let teardown = RtspRequest::new(RtspMethod::Teardown, "rtsp://fixture");
        receiver
            .process_request(&teardown, &mut resp)
            .await
            .unwrap();
        assert!(owner.poll().is_err());
        assert!(owner.terminal().is_some());
        assert_eq!(
            timeout(limit, phone_screen.read(&mut [0; 1]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let mut screen_wire = Vec::new();
        timeout(limit, car_screen.read_to_end(&mut screen_wire))
            .await
            .unwrap()
            .unwrap();
        let mut wire = BytesMut::from(screen_wire.as_slice());
        let mut video_decoder = AuthenticatedScreenDecoder::new([7; 32], screen_id, 512 * 1024).unwrap();
        assert!(matches!(
            video_decoder.decode(&mut wire).unwrap(),
            Some(RestrictedScreenEvent::Configuration(_))
        ));
        match video_decoder.decode(&mut wire).unwrap() {
            Some(RestrictedScreenEvent::Picture(p)) => assert_eq!(&p.into_payload()[..], idr.as_slice()),
            _ => panic!("missing authenticated car picture"),
        }
        assert!(wire.is_empty());
        let (drained, ()) = tokio::join!(f.tx.drain_teardown_queue(), async {
            for expected in [StreamType::Screen, StreamType::MainAudio] {
                let req = car::request(&mut f.requests, RtspMethod::Teardown).await;
                assert_eq!(req.teardown.as_ref().unwrap().streams[0].stream_type, expected);
                req.answer.send(Ok(None)).unwrap();
            }
        });
        drained.unwrap();
        assert!(f.tx.is_idle().await);
        drop(publisher);
        task.abort();
    }
    #[tokio::test]
    async fn dropped_owner_port_fences_queued_admission_even_with_live_publisher() {
        use crate::airplay::{Authority, AuthorityPublisher, Eligibility, Error, SessionConfig};
        use crate::airplay_adapter::H264Capabilities;
        use crate::airplay_owner_port::{MirrorAdmission, MirrorOwnerPort, MirrorOwnerRequest, SetupFence};
        use std::time::Instant;
        let (mut receiver, _store, client, offer) = fixture();
        verify(&mut receiver, &*client).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        initial(&mut receiver, timing.local_addr().unwrap().port()).await;
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        req.set_plist(Setup::new(&[StreamDescriptionScreen::new(
            7,
            StreamType::Screen,
            Duration::from_millis(75),
            "fixture",
        )
        .into()]))
            .unwrap();
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        receiver.process_request(&req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let transport = offer.await.unwrap().accept().await.unwrap();
        let now = Instant::now();
        let authority = Authority {
            epoch: 11,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        };
        let (mut publisher, reader) = AuthorityPublisher::new(authority, now).unwrap();
        let (mut port, mut owner) = MirrorOwnerPort::channel();
        let _reply = port
            .try_admit(MirrorAdmission {
                transport,
                authority: reader.clone(),
                config: SessionConfig::default(),
                capabilities: H264Capabilities {
                    max_width: 1920,
                    max_height: 1080,
                    max_level: 42,
                    baseline: true,
                    main: true,
                    high: true,
                },
                latency: Duration::from_millis(75),
                audio: None,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), owner.sleep())
            .await
            .unwrap();
        let Some(MirrorOwnerRequest::Admit(admission, _reply)) = owner.take() else {
            panic!("missing admission");
        };
        let (_, _, trust, _, _, _) = admission.transport.into_parts();
        let fence = SetupFence::new();
        let allow = fence.predicate(reader.clone(), trust, 11);
        assert!(allow());
        drop(port);
        assert!(!allow());
        assert!(matches!(reader.current(Instant::now()), Err(Error::Permission)));
        assert!(
            publisher
                .publish(
                    Authority {
                        observed_at: Instant::now(),
                        ..authority
                    },
                    Instant::now()
                )
                .is_err()
        );
    }
    #[tokio::test]
    async fn restricted_info_matches_offline_discovery_and_never_uses_legacy_sink() {
        use catplay_carplay::{
            carplay_rx::sink::VerifiedAudioOffer,
            common::{AirPlayFeature, AirPlayStatus},
            msg::{AudioFormat, AudioType, InfoMessage, InfoMessageResponse, InfoMessageTxtAirPlayResponse},
        };
        use std::collections::BTreeMap;
        fn decode_txt(mut bytes: &[u8]) -> BTreeMap<String, String> {
            let mut fields = BTreeMap::new();
            while let Some((&n, rest)) = bytes.split_first() {
                let (chunk, remaining) = rest.split_at(n as usize);
                let (key, value) = std::str::from_utf8(chunk).unwrap().split_once('=').unwrap();
                assert!(fields.insert(key.to_string(), value.to_string()).is_none());
                bytes = remaining;
            }
            fields
        }
        for audio in [false, true] {
            let (mut receiver, store, client, _screen_rx) = fixture();
            let (audio_tx, _audio_rx) = tokio::sync::oneshot::channel::<VerifiedAudioOffer>();
            if audio {
                receiver = receiver.with_verified_audio_offer(audio_tx).unwrap();
            }
            verify(&mut receiver, &*client).await;
            let req = RtspRequest::new(RtspMethod::Get, "/info");
            let mut resp = RtspResponse::new(None, HttpStatus::Ok);
            receiver.process_request(&req, &mut resp).await.unwrap();
            let info: InfoMessageResponse = resp.get_plist().unwrap();
            let mut expected = AirPlayFeature::SCREEN | AirPlayFeature::HK_PAIRING_AND_ENCRYPT;
            if audio {
                expected |= AirPlayFeature::AUDIO | AirPlayFeature::AUDIO_PCM;
            }
            assert_eq!(info.features, expected);
            assert_eq!(info.status_flags, if audio { AirPlayStatus::AUDIO } else { AirPlayStatus::empty() });
            assert!(!info.keep_alive_low_power);
            assert!(
                info.extended_features.is_empty()
                    && info.hid_devices.is_empty()
                    && info.audio_latencies.is_empty()
                    && info.hevc_info.is_none()
            );
            assert_eq!(info.audio_formats.len(), if audio { 2 } else { 0 });
            for (format, kind) in info
                .audio_formats
                .iter()
                .zip([AudioType::Default, AudioType::Media])
            {
                assert_eq!(format.stream_type, StreamType::MainAudio);
                assert_eq!(format.audio_type, Some(kind));
                assert!(format.audio_input_formats.is_none());
                assert_eq!(
                    format.audio_output_formats,
                    Some(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO)
                );
            }
            let descriptor = AirPlayReceiver::restricted_bonjour(store, "02:00:00:00:00:01".parse().unwrap(), true, audio);
            assert_eq!(descriptor.features, info.features);
            assert_eq!(descriptor.flags, info.status_flags);
            assert_eq!(descriptor.deviceid, info.device_id);
            assert_eq!(descriptor.model, info.model);
            let mut req = RtspRequest::new(RtspMethod::Get, "/info");
            req.set_plist(InfoMessage {
                qualifier: Some(vec!["txtAirPlay".into()]),
            })
            .unwrap();
            receiver.process_request(&req, &mut resp).await.unwrap();
            let txt: InfoMessageTxtAirPlayResponse = resp.get_plist().unwrap();
            let actual = decode_txt(&txt.txt_airplay);
            assert_eq!(actual, decode_txt(&descriptor.to_rtsp_info_string()));
            assert!(!actual.contains_key("vv") && !actual.contains_key("pw"));
            assert!(
                receiver
                    .process_request(&RtspRequest::new(RtspMethod::Post, "/fp-setup"), &mut resp)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn restricted_session_slot_survives_teardown_until_media_handle_drops() {
        let (_, store, client, _) = fixture();
        let shared = AirPlayServerShared::new();
        let (mut first, offer) = make_receiver(store.clone(), client.device_id(), shared.clone());
        let (mut second, _offer) = make_receiver(store, client.device_id(), shared);
        verify(&mut first, &*client).await;
        verify(&mut second, &*client).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = timing.local_addr().unwrap().port();
        initial(&mut first, port).await;
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        req.set_plist(InitialSetup {
            device_id: "fixture".into(),
            model: "fixture".into(),
            name: "fixture".into(),
            os_build_version: "fixture".into(),
            session_uuid: "00000000-0000-0000-0000-000000000001".into(),
            source_version: "fixture".into(),
            timing_port: port,
            is_screen_mirroring_session: true,
            ..Default::default()
        })
        .unwrap();
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        assert!(matches!(
            second.process_request(&req, &mut resp).await,
            Err(RtspError::StreamConflict(StreamType::Screen))
        ));
        let mut screen_req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        screen_req
            .set_plist(Setup::new(&[StreamDescriptionScreen::new(
                7,
                StreamType::Screen,
                Duration::from_millis(75),
                "fixture",
            )
            .into()]))
            .unwrap();
        let record = RtspRequest::new(RtspMethod::Record, "rtsp://fixture");
        assert!(first.process_request(&record, &mut resp).await.is_err());
        first.process_request(&screen_req, &mut resp).await.unwrap();
        let setup: SetupResponse = resp.get_plist().unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let media = offer.await.unwrap().accept().await.unwrap();
        first.process_request(&record, &mut resp).await.unwrap();
        assert!(first.process_request(&record, &mut resp).await.is_err());
        first
            .process_request(&RtspRequest::new(RtspMethod::Teardown, "rtsp://fixture"), &mut resp)
            .await
            .unwrap();
        assert!(matches!(
            second.process_request(&req, &mut resp).await,
            Err(RtspError::StreamConflict(StreamType::Screen))
        ));
        drop(media);
        second.process_request(&req, &mut resp).await.unwrap();
        assert!(first.process_request(&screen_req, &mut resp).await.is_err());
    }
    struct Wire {
        socket: tokio::net::TcpStream,
        codec: catplay_carplay::rtsp_transport::AirPlayTransportCodec,
        buffer: BytesMut,
        cseq: u32,
    }
    impl Wire {
        async fn connect(addr: std::net::SocketAddr) -> Self {
            Self {
                socket: tokio::net::TcpStream::connect(addr).await.unwrap(),
                codec: catplay_carplay::rtsp_transport::AirPlayTransportCodec::new(false),
                buffer: BytesMut::new(),
                cseq: 0,
            }
        }
        fn encode(&mut self, mut req: RtspRequest) -> BytesMut {
            self.cseq += 1;
            req.cseq = Some(self.cseq);
            let mut wire = BytesMut::new();
            self.codec.encode(vec![req.into()], &mut wire).unwrap();
            wire
        }
        async fn send(&mut self, wire: &[u8]) {
            use tokio::io::AsyncWriteExt;
            self.socket.write_all(wire).await.unwrap();
        }
        async fn response(&mut self) -> RtspResponse {
            use catplay_carplay::rtsp_transport::RtspFrame;
            use tokio::io::AsyncReadExt;
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(mut frames) = self.codec.decode(&mut self.buffer).unwrap() {
                        assert_eq!(frames.len(), 1);
                        let RtspFrame::Response(r) = frames.pop().unwrap() else {
                            panic!("expected response");
                        };
                        assert_eq!(r.cseq, Some(self.cseq));
                        return r;
                    }
                    assert_ne!(self.socket.read_buf(&mut self.buffer).await.unwrap(), 0);
                }
            })
            .await
            .unwrap()
        }
        async fn request(&mut self, req: RtspRequest) -> RtspResponse {
            let wire = self.encode(req);
            self.send(&wire).await;
            self.response().await
        }
        async fn m3(&mut self, client: &dyn HomekitStorage) -> (PairVerify, RtspRequest) {
            let (step, m1) = PairVerify::client().unwrap();
            let r = self
                .request(RtspRequest::post("/pair-verify", BytesMut::from(m1.as_slice())))
                .await;
            assert_eq!(r.status, HttpStatus::Ok);
            let (step, m3) = step.handle(client, &r.payload).unwrap();
            (step, RtspRequest::post("/pair-verify", BytesMut::from(m3.as_slice())))
        }
        async fn verify(&mut self, client: &dyn HomekitStorage) {
            let (step, m3) = self.m3(client).await;
            let r = self.request(m3).await;
            assert_eq!(r.status, HttpStatus::Ok);
            let (finish, _) = step.handle(client, &r.payload).unwrap();
            let PairVerify::Finish { shared_secret, .. } = finish else {
                panic!("missing verified secret");
            };
            self.codec
                .encrypt(catplay_carplay::cipher::AirPlayCipherSaltType::Control, shared_secret);
        }
        async fn closed(&mut self) {
            use tokio::io::AsyncReadExt;
            let mut buffer = [0; 4096];
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match self.socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
            .await
            .expect("control must close");
        }
    }
    fn initial_request(port: u16) -> RtspRequest {
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        req.set_plist(InitialSetup {
            device_id: "fixture".into(),
            model: "fixture".into(),
            name: "fixture".into(),
            os_build_version: "fixture".into(),
            session_uuid: "00000000-0000-0000-0000-000000000001".into(),
            source_version: "fixture".into(),
            timing_port: port,
            is_screen_mirroring_session: true,
            ..Default::default()
        })
        .unwrap();
        req
    }
    fn screen_request() -> RtspRequest {
        let mut req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        req.set_plist(Setup::new(&[StreamDescriptionScreen::new(
            7,
            StreamType::Screen,
            Duration::from_millis(75),
            "fixture",
        )
        .into()]))
            .unwrap();
        req
    }
    #[tokio::test]
    async fn encrypted_wire_pair_verify_setup_and_eof_revoke() {
        use catplay_carplay::rtsp_session::RtspReceiver;
        use catplay_tokio::TcpHelper;
        let (receiver, _store, client, offer) = fixture();
        let (_server, addr) = TcpHelper::accept_once("127.0.0.1:0", RtspReceiver::new(receiver)).unwrap();
        let mut wire = Wire::connect(addr).await;
        wire.verify(&*client).await;
        let packet = wire.encode(RtspRequest::new(RtspMethod::Get, "/info"));
        for chunk in packet.chunks(7) {
            wire.send(chunk).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(wire.response().await.status, HttpStatus::Ok);
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_eq!(
            wire.request(initial_request(timing.local_addr().unwrap().port()))
                .await
                .status,
            HttpStatus::Ok
        );
        let r = wire.request(screen_request()).await;
        assert_eq!(r.status, HttpStatus::Ok);
        let setup: SetupResponse = r.get_plist().unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let media = tokio::time::timeout(Duration::from_secs(2), offer)
            .await
            .unwrap()
            .unwrap()
            .accept()
            .await
            .unwrap();
        let (_, _, trust, _, _, _) = media.into_parts();
        assert!(trust.valid());
        assert_eq!(
            wire.request(RtspRequest::new(RtspMethod::Record, "rtsp://fixture"))
                .await
                .status,
            HttpStatus::Ok
        );
        drop(wire);
        tokio::time::timeout(Duration::from_secs(2), async {
            while trust.valid() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("EOF must revoke verified trust");
    }
    #[tokio::test]
    async fn encrypted_wire_tamper_revokes_existing_media() {
        use catplay_carplay::rtsp_session::RtspReceiver;
        use catplay_tokio::TcpHelper;
        let (receiver, _store, client, offer) = fixture();
        let (_server, addr) = TcpHelper::accept_once("127.0.0.1:0", RtspReceiver::new(receiver)).unwrap();
        let mut wire = Wire::connect(addr).await;
        wire.verify(&*client).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_eq!(
            wire.request(initial_request(timing.local_addr().unwrap().port()))
                .await
                .status,
            HttpStatus::Ok
        );
        let r = wire.request(screen_request()).await;
        let setup: SetupResponse = r.get_plist().unwrap();
        let _peer = tokio::net::TcpStream::connect(("127.0.0.1", setup.streams[0].data_port))
            .await
            .unwrap();
        let media = tokio::time::timeout(Duration::from_secs(2), offer)
            .await
            .unwrap()
            .unwrap()
            .accept()
            .await
            .unwrap();
        let (_, _, trust, _, _, _) = media.into_parts();
        assert!(trust.valid());
        let mut packet = wire.encode(RtspRequest::new(RtspMethod::Get, "/info"));
        *packet.last_mut().unwrap() ^= 1;
        wire.send(&packet).await;
        wire.closed().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while trust.valid() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("authentication failure must revoke trust");
    }
    #[tokio::test]
    async fn plaintext_pipeline_after_pair_verify_cannot_admit_media() {
        use catplay_carplay::rtsp_session::RtspReceiver;
        use catplay_tokio::TcpHelper;
        let (receiver, _store, client, offer) = fixture();
        let (_server, addr) = TcpHelper::accept_once("127.0.0.1:0", RtspReceiver::new(receiver)).unwrap();
        let mut wire = Wire::connect(addr).await;
        let (_, m3) = wire.m3(&*client).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut batch = wire.encode(m3);
        batch.extend_from_slice(&wire.encode(initial_request(timing.local_addr().unwrap().port())));
        batch.extend_from_slice(&wire.encode(screen_request()));
        wire.send(&batch).await;
        wire.closed().await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), offer)
                .await
                .unwrap()
                .is_err(),
            "plaintext pipeline must never yield a media offer"
        );
    }
    #[tokio::test]
    async fn unpaired_wire_setup_denied_and_offer_not_reusable() {
        use catplay_carplay::rtsp_session::RtspReceiver;
        use catplay_tokio::TcpHelper;
        let (receiver, _store, client, offer) = fixture();
        let (_server, addr) = TcpHelper::accept_once("127.0.0.1:0", RtspReceiver::new(receiver)).unwrap();
        let mut wire = Wire::connect(addr).await;
        let timing = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = timing.local_addr().unwrap().port();
        assert_ne!(wire.request(initial_request(port)).await.status, HttpStatus::Ok);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), offer)
                .await
                .unwrap()
                .is_err()
        );
        wire.verify(&*client).await;
        assert_ne!(wire.request(initial_request(port)).await.status, HttpStatus::Ok);
    }
}
