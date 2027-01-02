use std::time::Duration;

use async_trait::async_trait;
use catplay_carplay::{
    audio::{AudioPlayerBox, AudioRecorderBox, AudioStreamBasicDescription},
    carplay_rx::{AirPlayReceiverHandleRef, AirPlayReceiverSink},
    modes::AirPlayModeState,
    msg::{
        AudioFormat, AudioType, Command, ControllerFeature, InfoMessageResponse, StreamDescriptionPlayback,
        StreamDescriptionResponse, StreamType,
    },
    rtsp_frame::{RtspError, RtspResponse, RtspResult},
    screen::rx::ScreenReceiverSinkBox,
};
use catplay_iap2_client::CsmSessionBox;
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};

use crate::{now_playing_source::NowPlayingSource, proxy_rpc::tx_adapter::TxAdapter};

pub struct CarPlayRxSession {
    tx: Option<TxAdapter>,
    handle: Option<AirPlayReceiverHandleRef>,
    reject: bool,
    admission: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    now_playing: Option<NowPlayingSource>,
}

impl CarPlayRxSession {
    pub fn new(tx: TxAdapter) -> Self {
        Self {
            tx: Some(tx),
            handle: None,
            reject: false,
            admission: None,
            now_playing: None,
        }
    }

    pub fn reject() -> Self {
        Self {
            tx: None,
            handle: None,
            reject: true,
            admission: None,
            now_playing: None,
        }
    }

    pub(crate) fn with_admission(mut self, admission: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.admission = Some(Box::new(admission));
        self
    }

    pub(crate) fn with_now_playing(mut self, source: Option<NowPlayingSource>) -> Self {
        self.now_playing = source;
        self
    }

    fn tx(&mut self) -> &mut TxAdapter {
        self.tx.as_mut().expect("missing TX adapter")
    }

    fn reject_if_needed(&self) -> RtspResult<()> {
        if self.reject || self.admission.as_ref().is_some_and(|admit| !admit()) {
            return Err(RtspError::UnexpectedState("no TX session while RX has connected".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl AirPlayReceiverSink for CarPlayRxSession {
    fn init(&mut self, session: AirPlayReceiverHandleRef) -> RtspResult<()> {
        self.reject_if_needed()?;
        self.handle.replace(session.clone());
        self.tx().on_init(session);
        Ok(())
    }

    async fn open_audio(
        &mut self,
        latency: Duration,
        stream_type: StreamType,
        audio_type: AudioType,
        audio_format: AudioFormat,
        pcm_format: AudioStreamBasicDescription,
        duplex: bool,
    ) -> RtspResult<AudioPlayerBox<i16>> {
        self.reject_if_needed()?;
        self.tx()
            .proxy_audio(latency, stream_type, audio_type, audio_format, pcm_format, duplex)
            .await
    }

    async fn open_microphone(
        &mut self,
        stream_type: StreamType,
        audio_type: AudioType,
        pcm_format: AudioStreamBasicDescription,
    ) -> RtspResult<AudioRecorderBox<i16>> {
        self.reject_if_needed()?;
        self.tx()
            .proxy_microphone(stream_type, audio_type, pcm_format)
            .await
    }

    async fn on_record(&mut self) -> RtspResult<()> {
        self.reject_if_needed()?;
        self.tx().proxy_record().await
    }

    async fn open_iap2(&mut self) -> Option<CsmSessionBox> {
        if self.reject_if_needed().is_err() {
            return None;
        }
        self.now_playing.as_ref().map(NowPlayingSource::open)
    }

    async fn on_info(&mut self, info: &mut InfoMessageResponse) {
        if self.reject_if_needed().is_err() {
            return;
        }

        self.tx().proxy_info(info).await
    }

    async fn on_initial_setup(&mut self) -> RtspResult<()> {
        self.reject_if_needed()?;
        self.tx().on_initial_setup().await
    }

    async fn negotiate_features(&mut self, offered: &[ControllerFeature]) -> Vec<ControllerFeature> {
        if self.reject_if_needed().is_err() {
            return vec![];
        }

        self.tx().proxy_features(offered).await
    }

    async fn open_screen(&mut self, latency: Duration) -> RtspResult<ScreenReceiverSinkBox> {
        self.reject_if_needed()?;
        self.tx().proxy_screen(latency).await
    }

    async fn open_alt_screen(&mut self, latency: Duration, uuid: Option<String>) -> RtspResult<ScreenReceiverSinkBox> {
        self.reject_if_needed()?;
        self.tx().proxy_alt_screen(latency, uuid).await
    }

    async fn open_playback(&mut self, request: StreamDescriptionPlayback) -> RtspResult<StreamDescriptionResponse> {
        self.reject_if_needed()?;
        self.tx().proxy_playback_setup(request).await
    }

    async fn teardown_playback(&mut self, stream_id: Option<u64>) -> RtspResult<()> {
        self.reject_if_needed()?;
        self.tx().proxy_playback_teardown(stream_id).await
    }

    async fn on_command_raw(&mut self, command: &Command) -> RtspResult<RtspResponse> {
        self.reject_if_needed()?;
        self.tx().proxy_cmd_and_spy(command).await
    }

    async fn on_modes(&mut self, modes: &AirPlayModeState) {
        if self.reject_if_needed().is_err() { return; }
        if let Some(tx) = self.tx.as_mut() {
            tx.on_modes(*modes).await
        }
    }
}

impl EventReconciler for CarPlayRxSession {
    type Error = RtspError;
}

impl EventSleeper for CarPlayRxSession {}

impl AsyncShutdown for CarPlayRxSession {
    async fn shutdown(&mut self) {
        if self.reject {
            return;
        }

        self.tx().on_shutdown().await;
    }
}

impl Drop for CarPlayRxSession {
    fn drop(&mut self) {
        if self.reject {
            return;
        }

        self.tx().on_drop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use catplay_carplay::msg::{CommandForceKeyFrame, CommandPlayback, CommandType, Display};
    use catplay_plist::{Dictionary, Value};
    use catplay_util::mpsc;
    use futures::{FutureExt, StreamExt};

    use super::*;
    use crate::{
        proxy::pcm_proxy::PcmProxyPlayer,
        proxy_rpc::tx_adapter::{TxAdapterAction, TxAdapterOp},
    };

    fn pcm_format() -> AudioStreamBasicDescription {
        AudioFormat::PCM_48000_STEREO.as_asbd().unwrap()
    }

    fn adapter() -> (TxAdapter, mpsc::UnboundedReceiver<TxAdapterOp>) {
        let (car, ops) = mpsc::unbounded();
        (TxAdapter::new(car), ops)
    }

    fn session() -> (CarPlayRxSession, mpsc::UnboundedReceiver<TxAdapterOp>) {
        let (tx, ops) = adapter();
        (CarPlayRxSession::new(tx), ops)
    }

    fn recorder() -> AudioRecorderBox<i16> {
        Box::new(PcmProxyPlayer::pair().1)
    }

    fn no_forwarded_op(ops: &mut mpsc::UnboundedReceiver<TxAdapterOp>) {
        assert!(ops.next().now_or_never().is_none(), "operation was forwarded");
    }

    async fn next_op(ops: &mut mpsc::UnboundedReceiver<TxAdapterOp>) -> TxAdapterAction {
        ops.next().await.expect("adapter op").action
    }

    async fn open_audio(
        session: &mut CarPlayRxSession,
        ops: &mut mpsc::UnboundedReceiver<TxAdapterOp>,
        duplex: bool,
        pending_mic: Option<AudioRecorderBox<i16>>,
    ) -> RtspResult<AudioPlayerBox<i16>> {
        let opening = session.open_audio(
            Duration::from_millis(250),
            StreamType::MainAudio,
            AudioType::Telephony,
            AudioFormat::PCM_48000_STEREO,
            pcm_format(),
            duplex,
        );
        let responding = async {
            match next_op(ops).await {
                TxAdapterAction::SetupAudio {
                    duplex: forwarded,
                    response,
                    ..
                } => {
                    assert_eq!(forwarded, duplex);
                    let (player, _) = PcmProxyPlayer::pair();
                    let sent = response.send(Ok((Box::new(player) as AudioPlayerBox<i16>, pending_mic)));
                    assert!(sent.is_ok(), "adapter dropped the audio request");
                }
                _ => panic!("expected SetupAudio"),
            }
        };
        let (result, ()) = tokio::join!(opening, responding);
        result
    }

    fn playback_request() -> StreamDescriptionPlayback {
        StreamDescriptionPlayback::from_value(Value::Dictionary(Dictionary::from_iter([
            ("type", Value::from(130u64)),
            ("clientTypeUUID", Value::from("A6B27562-B43A-4F2D-B75F-82391E250194")),
            ("clientUUID", Value::from("phone-client")),
            ("channelID", Value::from(1u64)),
            ("futureKey", Value::from("kept")),
        ])))
        .unwrap()
    }

    #[tokio::test]
    async fn playback_setup_and_teardown_forward_to_car_without_losing_fields() {
        let (mut session, mut ops) = session();
        let request = playback_request();
        let expected_raw = request.raw().clone();
        let opening = session.open_playback(request.clone());
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::SetupPlayback { request, response } => {
                    assert_eq!(request.raw(), &expected_raw);
                    assert_eq!(request.client_uuid(), Some("phone-client"));
                    let sent = response.send(Ok(StreamDescriptionResponse::new_playback(21474836481)));
                    assert!(sent.is_ok(), "adapter dropped playback setup");
                }
                _ => panic!("expected SetupPlayback"),
            }
        };
        let (result, ()) = tokio::join!(opening, responding);
        let response = result.unwrap();
        assert_eq!(response.stream_type, StreamType::VideoPlayback);
        assert_eq!(response.stream_id, Some(21474836481));
        assert_eq!(response.data_port, 0);

        let teardown = session.teardown_playback(Some(21474836481));
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::TeardownPlayback { stream_id, response } => {
                    assert_eq!(stream_id, Some(21474836481));
                    response.send(Ok(())).unwrap();
                }
                _ => panic!("expected TeardownPlayback"),
            }
        };
        let (result, ()) = tokio::join!(teardown, responding);
        result.unwrap();
    }

    #[tokio::test]
    async fn playback_command_and_stream_id_forward_to_car() {
        let (mut session, mut ops) = session();
        let command = Command::Playback(CommandPlayback::new(
            CommandType::InsertPlayQueueItem,
            Value::Dictionary(Dictionary::from_iter([
                ("type", Value::from("insertPlayQueueItem")),
                (
                    "params",
                    Value::Dictionary(Dictionary::from_iter([
                        (
                            "item",
                            Value::Dictionary(Dictionary::from_iter([
                                ("uuid", Value::from("item-uuid")),
                                ("unknownFutureKey", Value::from("kept")),
                            ])),
                        ),
                    ])),
                ),
            ])),
        ))
        .with_stream_id(Some("21474836481".into()));
        let sending = session.on_command_raw(&command);
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::Command {
                    command: forwarded,
                    response,
                } => {
                    assert_eq!(forwarded, command);
                    assert_eq!(forwarded.stream_id(), Some("21474836481"));
                    response
                        .send(RtspResponse::new(None, catplay_carplay::rtsp_frame::HttpStatus::Ok))
                        .unwrap();
                }
                _ => panic!("expected Command"),
            }
        };
        let (result, ()) = tokio::join!(sending, responding);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn rejecting_session_blocks_operations_before_forwarding() {
        let mut session = CarPlayRxSession::reject();

        assert!(
            session
                .open_audio(
                    Duration::from_millis(250),
                    StreamType::MainAudio,
                    AudioType::Telephony,
                    AudioFormat::PCM_48000_STEREO,
                    pcm_format(),
                    true,
                )
                .await
                .is_err()
        );
        assert!(
            session
                .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
                .await
                .is_err()
        );
        assert!(session.on_record().await.is_err());
        assert!(session.on_initial_setup().await.is_err());
        assert!(
            session
                .open_screen(Duration::from_millis(250))
                .await
                .is_err()
        );
        assert!(
            session
                .open_alt_screen(Duration::from_millis(250), None)
                .await
                .is_err()
        );
        assert!(
            session
                .on_command_raw(&Command::ForceKeyFrame(CommandForceKeyFrame { uuid: None }))
                .await
                .is_err()
        );
        assert!(
            session
                .negotiate_features(&[ControllerFeature::UiContext])
                .await
                .is_empty()
        );
        assert!(session.open_iap2().await.is_none());
        let mut info = InfoMessageResponse::default();
        session.on_info(&mut info).await;
        session.on_modes(&AirPlayModeState::default()).await;
        session.shutdown().await;
    }

    #[tokio::test]
    async fn iap2_opens_only_for_an_admitted_session_with_a_now_playing_source() {
        let source = NowPlayingSource::new(Arc::new(NoMfi), "synthetic".into(), Default::default());

        let (mut plain, _ops) = session();
        assert!(plain.open_iap2().await.is_none());

        let (tx, _ops) = adapter();
        let mut denied = CarPlayRxSession::new(tx)
            .with_admission(|| false)
            .with_now_playing(Some(source.clone()));
        assert!(denied.open_iap2().await.is_none());
        let mut rejected = CarPlayRxSession::reject().with_now_playing(Some(source.clone()));
        assert!(rejected.open_iap2().await.is_none());

        let (tx, _ops) = adapter();
        let mut admitted = CarPlayRxSession::new(tx).with_now_playing(Some(source));
        assert!(admitted.open_iap2().await.is_some());
    }

    struct NoMfi;

    impl catplay_mfi::MfiDevice for NoMfi {
        fn read_certificate(&self) -> catplay_mfi::MfiResult<Vec<u8>> {
            Ok(Vec::new())
        }

        fn generate_challenge_response(&self, _challenge: &[u8]) -> catplay_mfi::MfiResult<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn admission_gate_blocks_until_admitted_and_then_forwards() {
        let (tx, mut ops) = adapter();
        let admitted = Arc::new(AtomicBool::new(false));
        let gate = admitted.clone();
        let mut session = CarPlayRxSession::new(tx).with_admission(move || gate.load(Ordering::Acquire));

        assert!(
            session
                .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
                .await
                .is_err()
        );
        no_forwarded_op(&mut ops);

        admitted.store(true, Ordering::Release);
        let _player = open_audio(&mut session, &mut ops, false, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn duplex_audio_hands_the_pending_microphone_to_open_microphone_once() {
        let (mut session, mut ops) = session();

        let _player = open_audio(&mut session, &mut ops, true, Some(recorder()))
            .await
            .unwrap();
        let _mic = session
            .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
            .await
            .unwrap();

        assert!(matches!(
            session
                .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
                .await,
            Err(RtspError::NotSupported)
        ));
    }

    #[tokio::test]
    async fn non_duplex_audio_has_no_pending_microphone() {
        let (mut session, mut ops) = session();

        let _player = open_audio(&mut session, &mut ops, false, None)
            .await
            .unwrap();

        assert!(matches!(
            session
                .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
                .await,
            Err(RtspError::NotSupported)
        ));
    }

    #[tokio::test]
    async fn failed_audio_setup_leaves_no_pending_microphone() {
        let (mut session, mut ops) = session();
        let opening = session.open_audio(
            Duration::from_millis(250),
            StreamType::MainAudio,
            AudioType::Telephony,
            AudioFormat::PCM_48000_STEREO,
            pcm_format(),
            true,
        );
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::SetupAudio { response, .. } => {
                    let sent = response.send(Err(RtspError::NotSupported));
                    assert!(sent.is_ok(), "adapter dropped the audio request");
                }
                _ => panic!("expected SetupAudio"),
            }
        };
        let (result, ()) = tokio::join!(opening, responding);
        assert!(matches!(result, Err(RtspError::NotSupported)));

        assert!(matches!(
            session
                .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
                .await,
            Err(RtspError::NotSupported)
        ));
    }

    #[tokio::test]
    async fn retired_source_drops_the_pending_microphone() {
        let (mut session, mut ops) = session();

        let _player = open_audio(&mut session, &mut ops, true, Some(recorder()))
            .await
            .unwrap();
        session.tx().source().retire();

        assert!(matches!(
            session
                .open_microphone(StreamType::MainAudio, AudioType::Telephony, pcm_format())
                .await,
            Err(RtspError::Closed)
        ));
    }

    #[tokio::test]
    async fn on_info_applies_the_car_patched_response() {
        let (mut session, mut ops) = session();
        let mut info = InfoMessageResponse::default();
        let patching = session.on_info(&mut info);
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::PatchInfo { mut info, patched } => {
                    info.displays = vec![Display {
                        uuid: "patched".into(),
                        ..Default::default()
                    }];
                    patched.send(info).unwrap();
                }
                _ => panic!("expected PatchInfo"),
            }
        };
        let ((), ()) = tokio::join!(patching, responding);

        assert_eq!(info.displays.len(), 1);
        assert_eq!(info.displays[0].uuid, "patched");
    }

    #[tokio::test]
    async fn on_command_raw_forwards_and_returns_the_car_response() {
        let (mut session, mut ops) = session();
        let command = Command::ForceKeyFrame(CommandForceKeyFrame { uuid: None });
        let sending = session.on_command_raw(&command);
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::Command {
                    command: forwarded,
                    response,
                } => {
                    assert_eq!(forwarded, Command::ForceKeyFrame(CommandForceKeyFrame { uuid: None }));
                    response
                        .send(RtspResponse::new(None, catplay_carplay::rtsp_frame::HttpStatus::Ok))
                        .unwrap();
                }
                _ => panic!("expected Command"),
            }
        };
        let (result, ()) = tokio::join!(sending, responding);

        assert!(matches!(result.unwrap().status, catplay_carplay::rtsp_frame::HttpStatus::Ok));
    }

    #[tokio::test]
    async fn negotiate_features_forwards_offered_and_returns_the_car_answer() {
        let (mut session, mut ops) = session();
        let offered = [ControllerFeature::UiContext, ControllerFeature::AltScreen];
        let negotiating = session.negotiate_features(&offered);
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::NegotiateFeatures { offered, enabled } => {
                    assert_eq!(offered, vec![ControllerFeature::UiContext, ControllerFeature::AltScreen]);
                    enabled.send(vec![ControllerFeature::AltScreen]).unwrap();
                }
                _ => panic!("expected NegotiateFeatures"),
            }
        };
        let (enabled, ()) = tokio::join!(negotiating, responding);

        assert_eq!(enabled, vec![ControllerFeature::AltScreen]);
    }

    #[tokio::test]
    async fn negotiate_features_fails_closed_without_a_car_channel() {
        let (mut session, ops) = session();
        drop(ops);

        assert!(
            session
                .negotiate_features(&[ControllerFeature::UiContext])
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn on_modes_waits_until_the_car_consumes_it() {
        let (mut session, mut ops) = session();
        let modes = AirPlayModeState::default();
        let sending = session.on_modes(&modes);
        let responding = async {
            match next_op(&mut ops).await {
                TxAdapterAction::Modes {
                    modes: forwarded,
                    consumed,
                } => {
                    assert_eq!(forwarded, modes);
                    consumed.send(()).unwrap();
                }
                _ => panic!("expected Modes"),
            }
        };
        let ((), ()) = tokio::join!(sending, responding);
    }

    #[tokio::test]
    async fn on_record_is_accepted_without_a_car_round_trip() {
        let (mut session, mut ops) = session();

        assert!(session.on_record().await.is_ok());
        no_forwarded_op(&mut ops);
    }
}
