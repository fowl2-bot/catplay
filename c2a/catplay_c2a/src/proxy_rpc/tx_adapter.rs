use std::{sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}}, time::Duration};

use catplay_carplay::{
    audio::{AudioPlayerBox, AudioRecorderBox, AudioStreamBasicDescription},
    carplay_rx::AirPlayReceiverHandleRef,
    modes::AirPlayModeState,
    msg::{
        AudioFormat, AudioType, Command, ControllerFeature, InfoMessageResponse, StreamDescriptionPlayback,
        StreamDescriptionResponse, StreamType,
    },
    rtsp_frame::{RtspError, RtspResponse, RtspResult},
    screen::rx::ScreenReceiverSinkBox,
};
use catplay_util::{mpsc, oneshot};
use log::{debug, info, warn};

use crate::{
    audio_diagnostics::{audio_type_label, format_label, stream_type_label},
    proxy::pcm_proxy::PcmProxyRevocation,
    proxy_rpc::{ScreenProxyOp, proxy_screen::ScreenProxy},
};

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
    output: Mutex<Option<Arc<OutputEpoch>>>,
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

    /// Create an output epoch only after the manager has drained its previous
    /// physical output. A still-live claim cannot be replaced implicitly.
    pub(crate) fn claim_output(&self) -> RtspResult<OutputLease> {
        let mut output = self.0.output.lock().unwrap();
        if self.retired() || output.as_ref().is_some_and(|epoch| !epoch.revoked.load(Ordering::Acquire)) {
            return Err(RtspError::Closed);
        }
        let epoch = Arc::new(OutputEpoch::default());
        *output = Some(epoch.clone());
        Ok(OutputLease { source: self.clone(), epoch })
    }

    pub(crate) fn retire(&self) {
        let mut output = self.0.output.lock().unwrap();
        self.0.retired.store(true, Ordering::Release);
        if let Some(epoch) = output.take() { epoch.revoke(); }
    }
}

#[derive(Default)]
struct OutputEpoch {
    revoked: AtomicBool,
    audio: Mutex<Vec<PcmProxyRevocation>>,
}

impl OutputEpoch {
    fn revoke(&self) {
        let mut audio = self.audio.lock().unwrap();
        self.revoked.store(true, Ordering::Release);
        for route in audio.drain(..) { route.revoke(); }
    }
}

/// A selected-output epoch is distinct from the authenticated connection.
/// Deferred work must retain this exact token, not look up a later epoch.
#[derive(Clone)]
pub(crate) struct OutputLease {
    source: PhoneSession,
    epoch: Arc<OutputEpoch>,
}

impl OutputLease {
    pub(crate) fn same(&self, source: &PhoneSession) -> bool { self.source.same(source) }
    pub(crate) fn retired(&self) -> bool {
        self.source.retired() || self.epoch.revoked.load(Ordering::Acquire)
    }

    pub(crate) fn register_audio(&self, route: PcmProxyRevocation) -> RtspResult<()> {
        let mut audio = self.epoch.audio.lock().unwrap();
        if self.retired() {
            route.revoke();
            return Err(RtspError::Closed);
        }
        audio.retain(PcmProxyRevocation::alive);
        audio.push(route);
        Ok(())
    }

    pub(crate) fn release(&self) { self.epoch.revoke(); }

    // Legacy path: disconnect ends both connection and selected output.
    pub(crate) fn retire(&self) {
        self.release();
        self.source.retire();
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
    SetupPlayback {
        request: StreamDescriptionPlayback,
        response: oneshot::Sender<RtspResult<StreamDescriptionResponse>>,
    },
    TeardownPlayback {
        stream_id: Option<u64>,
        response: oneshot::Sender<RtspResult<()>>,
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
        if self.source.retired() {
            drop(pending_mic);
            warn!(
                "iPhone audio proxy failed: reason=source_retired stream_type={} audio_type={} input={} pending_mic=dropped",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                duplex
            );
            return Err(RtspError::Closed);
        }
        self.pending_mic = pending_mic;
        info!(
            "iPhone audio proxy accepted: stream_type={} audio_type={} audio_format={} input={} latency_ms={} pending_mic={}",
            stream_type_label(stream_type),
            audio_type_label(audio_type),
            format_label(audio_format),
            duplex,
            latency.as_millis(),
            if self.pending_mic.is_some() { "present" } else { "none" }
        );
        Ok(player)
    }

    pub async fn proxy_microphone(
        &mut self,
        stream_type: StreamType,
        audio_type: AudioType,
        pcm_format: AudioStreamBasicDescription,
    ) -> RtspResult<AudioRecorderBox<i16>> {
        if self.source.retired() {
            let had_pending = self.pending_mic.take().is_some();
            warn!(
                "iPhone microphone proxy failed: reason=source_retired stream_type={} audio_type={} pending_mic={}",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                if had_pending { "dropped" } else { "none" }
            );
            return Err(RtspError::Closed);
        }
        match self.pending_mic.take() {
            Some(mic) => {
                info!(
                    "iPhone microphone proxy accepted: stream_type={} audio_type={} sample_rate={} channels={} pending_mic=taken",
                    stream_type_label(stream_type),
                    audio_type_label(audio_type),
                    pcm_format.sample_rate,
                    pcm_format.channels_per_frame
                );
                Ok(mic)
            }
            None => {
                warn!(
                    "iPhone microphone proxy failed: reason=no_pending_mic stream_type={} audio_type={} pending_mic=missing",
                    stream_type_label(stream_type),
                    audio_type_label(audio_type)
                );
                warn!("Attempted to open microphone stream, but none was pre-initialized! {stream_type:?}, {audio_type:?}");
                Err(RtspError::NotSupported)
            }
        }
    }

    pub async fn proxy_record(&mut self) -> RtspResult<()> {
        info!("iPhone has notified about RECORD (ignored for now)");
        Ok(())
    }

    pub async fn proxy_playback_setup(&mut self, request: StreamDescriptionPlayback) -> RtspResult<StreamDescriptionResponse> {
        let os = oneshot::channel();
        self.send(TxAdapterAction::SetupPlayback {
            request,
            response: os.0,
        });
        os.1.await.map_err(|_| RtspError::Closed)?
    }

    pub async fn proxy_playback_teardown(&mut self, stream_id: Option<u64>) -> RtspResult<()> {
        let os = oneshot::channel();
        self.send(TxAdapterAction::TeardownPlayback {
            stream_id,
            response: os.0,
        });
        os.1.await.map_err(|_| RtspError::Closed)?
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

#[cfg(test)]
mod output_lease_tests {
    use super::*;

    #[test]
    fn reselection_never_reactivates_old_epoch() {
        let a = PhoneSession::default();
        let b = PhoneSession::default();
        let a1 = a.claim_output().unwrap();
        assert!(a.claim_output().is_err());
        a1.release();
        assert!(!a.retired());
        let b1 = b.claim_output().unwrap();
        assert!(a1.retired());
        b1.release();
        let a2 = a.claim_output().unwrap();
        assert!(a1.retired());
        assert!(b1.retired());
        assert!(!a2.retired());
        a1.release();
        assert!(!a2.retired());
        a.retire();
        assert!(a2.retired());
        assert!(a.claim_output().is_err());
    }
}
