use std::{sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}}, time::Duration};

use catplay_carplay::{
    audio::{AudioPlayerBox, AudioRecorderBox, AudioStreamBasicDescription},
    carplay_rx::AirPlayReceiverHandleRef,
    modes::AirPlayModeState,
    msg::{AudioFormat, AudioType, Command, ControllerFeature, InfoMessageResponse, StreamType},
    rtsp_frame::{RtspError, RtspResponse, RtspResult},
    screen::rx::ScreenReceiverSinkBox,
};
use catplay_util::{mpsc, oneshot};
use log::{debug, info, warn};

use crate::{proxy::pcm_proxy::PcmProxyRevocation, proxy_rpc::{ScreenProxyOp, proxy_screen::ScreenProxy}};

pub struct TxAdapter {
    car: mpsc::UnboundedSender<TxAdapterOp>,
    source: PhoneSession,
    pending_mic: Option<AudioRecorderBox<i16>>,
    handle: Option<AirPlayReceiverHandleRef>,
}

/// Local session identity: cannot collide with a different receiver instance.
#[derive(Clone, Default)]
pub(crate) struct PhoneSession(Arc<PhoneSessionState>);

#[derive(Default)]
struct PhoneSessionState {
    retired: AtomicBool,
    audio: Mutex<Vec<PcmProxyRevocation>>,
}

#[derive(Clone)]
pub(crate) struct WeakPhoneSession(Weak<PhoneSessionState>);

impl WeakPhoneSession {
    pub(crate) fn upgrade(&self) -> Option<PhoneSession> {
        self.0.upgrade().map(PhoneSession)
    }
}

impl PhoneSession {
    pub(crate) fn downgrade(&self) -> WeakPhoneSession {
        WeakPhoneSession(Arc::downgrade(&self.0))
    }

    pub(crate) fn same(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub(crate) fn retired(&self) -> bool { self.0.retired.load(Ordering::Acquire) }

    pub(crate) fn register_audio(&self, route: PcmProxyRevocation) -> RtspResult<()> {
        let mut audio = self.0.audio.lock().unwrap();
        if self.retired() {
            route.revoke();
            return Err(RtspError::Closed);
        }
        audio.retain(PcmProxyRevocation::alive);
        audio.push(route);
        Ok(())
    }

    pub(crate) fn retire(&self) {
        let mut audio = self.0.audio.lock().unwrap();
        self.0.retired.store(true, Ordering::Release);
        for route in audio.drain(..) { route.revoke(); }
    }
}

pub struct TxAdapterOp {
    pub(crate) source: PhoneSession,
    pub(crate) action: TxAdapterAction,
}

pub(crate) enum TxAdapterAction {
    IphoneConnected {
        handle: AirPlayReceiverHandleRef,
        admitted: oneshot::Sender<RtspResult<()>>,
    },
    IphoneDisconnected,
    ScreenChannel {
        channel: mpsc::UnboundedReceiver<ScreenProxyOp>,
    },
    AltScreenChannel {
        channel: mpsc::UnboundedReceiver<ScreenProxyOp>,
        uuid: Option<String>,
    },
    NegotiateFeatures {
        offered: Vec<ControllerFeature>,
        enabled: oneshot::Sender<Vec<ControllerFeature>>,
    },
    Modes {
        modes: AirPlayModeState,
        consumed: oneshot::Sender<()>,
    },
    Command {
        command: Command,
        response: oneshot::Sender<RtspResponse>,
    },
    PatchInfo {
        info: InfoMessageResponse,
        patched: oneshot::Sender<InfoMessageResponse>,
    },
    SetupAudio {
        latency: Duration,
        stream_type: StreamType,
        audio_type: AudioType,
        audio_format: AudioFormat,
        pcm_format: AudioStreamBasicDescription,
        duplex: bool,

        response: oneshot::Sender<RtspResult<(AudioPlayerBox<i16>, Option<AudioRecorderBox<i16>>)>>,
    },
}

impl TxAdapter {
    pub fn new(car: mpsc::UnboundedSender<TxAdapterOp>) -> Self {
        Self {
            car,
            source: PhoneSession::default(),
            pending_mic: None,
            handle: None,
        }
    }

    pub(crate) fn source(&self) -> &PhoneSession { &self.source }

    fn send(&self, action: TxAdapterAction) {
        let _ = self.car.unbounded_send(TxAdapterOp { source: self.source.clone(), action });
    }

    pub async fn proxy_cmd_and_spy(&mut self, command: &Command) -> RtspResult<RtspResponse> {
        // Received over Wi-Fi; blocks RTSP thread
        let os = oneshot::channel();
        let op = TxAdapterAction::Command {
            command: command.clone(),
            response: os.0,
        };
        self.send(op);
        os.1.await.map_err(|_| RtspError::Closed)
    }

    pub async fn proxy_audio(
        &mut self,
        latency: Duration,
        stream_type: StreamType,
        audio_type: AudioType,
        audio_format: AudioFormat,
        pcm_format: AudioStreamBasicDescription,
        duplex: bool,
    ) -> RtspResult<AudioPlayerBox<i16>> {
        let os = oneshot::channel();
        self.send(TxAdapterAction::SetupAudio {
            latency,
            stream_type,
            audio_type,
            audio_format,
            pcm_format,
            duplex,
            response: os.0,
        });

        let (player, pending_mic) = os.1.await.map_err(|_| RtspError::Closed)??;
        if self.source.retired() { return Err(RtspError::Closed); }
        self.pending_mic = pending_mic;
        Ok(player)
    }

    pub async fn proxy_microphone(
        &mut self,
        stream_type: StreamType,
        audio_type: AudioType,
        _pcm_format: AudioStreamBasicDescription,
    ) -> RtspResult<AudioRecorderBox<i16>> {
        if self.source.retired() {
            self.pending_mic.take();
            return Err(RtspError::Closed);
        }
        match self.pending_mic.take() {
            Some(mic) => Ok(mic),
            None => {
                warn!("Attempted to open microphone stream, but none was pre-initialized! {stream_type:?}, {audio_type:?}");
                Err(RtspError::NotSupported)
            }
        }
    }

    pub async fn proxy_record(&mut self) -> RtspResult<()> {
        info!("iPhone has notified about RECORD (ignored for now)");
        Ok(())
    }

    pub async fn proxy_info(&mut self, info: &mut InfoMessageResponse) {
        let os = oneshot::channel();
        self.send(TxAdapterAction::PatchInfo {
            info: info.clone(),
            patched: os.0,
        });
        match os.1.await {
            Err(_) => {
                debug!("Returning unpatched info")
            }
            Ok(v) => {
                *info = v;
            }
        }
    }

    pub async fn proxy_screen(&mut self, _latency: Duration) -> RtspResult<ScreenReceiverSinkBox> {
        let screen = ScreenProxy::new(self.handle.clone().expect("handle missing"));
        let channel = screen.1;
        self.send(TxAdapterAction::ScreenChannel { channel });
        Ok(Box::new(screen.0))
    }

    pub async fn proxy_alt_screen(&mut self, _latency: Duration, uuid: Option<String>) -> RtspResult<ScreenReceiverSinkBox> {
        let screen = ScreenProxy::new(self.handle.clone().expect("handle missing"));
        let channel = screen.1;
        self.send(TxAdapterAction::AltScreenChannel { channel, uuid });
        Ok(Box::new(screen.0))
    }

    pub async fn proxy_features(&mut self, offered: &[ControllerFeature]) -> Vec<ControllerFeature> {
        let os = oneshot::channel();
        self.send(TxAdapterAction::NegotiateFeatures {
            offered: offered.into(),
            enabled: os.0,
        });
        os.1.await.unwrap_or_default()
    }

    pub fn on_init(&mut self, handle: AirPlayReceiverHandleRef) {
        // Receiver::init precedes the shared AirPlay session lock. Do not
        // claim the car here: a failed lock attempt must be side-effect free.
        self.handle.replace(handle);
    }

    pub async fn on_initial_setup(&mut self) -> RtspResult<()> {
        let handle = self.handle.clone().ok_or(RtspError::Closed)?;
        if self.source.retired() { return Err(RtspError::Closed); }
        let (admitted, result) = oneshot::channel();
        self.send(TxAdapterAction::IphoneConnected { handle, admitted });
        result.await.map_err(|_| RtspError::Closed)?
    }

    pub async fn on_shutdown(&mut self) {}

    pub fn on_drop(&mut self) {
        self.source.retire();
        self.pending_mic.take();
        self.send(TxAdapterAction::IphoneDisconnected {});
    }

    pub async fn on_modes(&mut self, modes: AirPlayModeState) {
        let os = oneshot::channel();
        self.send(TxAdapterAction::Modes { modes, consumed: os.0 });
        let _ = os.1.await;
    }
}
