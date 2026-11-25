//! Real signed PairVerify + restricted RTSP handler fixture. Does not
//! run an advertised service or exercise control ciphertext framing.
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
    impl AirPlayReceiverSink for NoLegacySink {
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
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut receiver = AirPlayReceiver::new(
            "lo",
            "02:00:00:00:00:01".parse().unwrap(),
            server.clone(),
            None,
            AirPlayServerShared::new(),
            Box::new(NoLegacySink),
            AirPlayReceiverProfile::AppleTV,
        )
        .with_verified_mirror_offer(client.device_id(), tx)
        .unwrap();
        receiver.bind_ip = "127.0.0.1:123".parse().unwrap();
        receiver.peer_ip = "127.0.0.1:456".parse().unwrap();
        (receiver, server, client, rx)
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
}
