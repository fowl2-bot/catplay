use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::ScreenReceiverSink,
    video::{AvccConfigExtended, EncodedVideoFrame},
};
use catplay_util::AsyncShutdown;
use catplay_util::{mpsc, oneshot};
use log::warn;
use std::{sync::{Arc, Mutex}, time::Duration};
use tokio::sync::watch;
use tokio::time::timeout;

pub enum ScreenProxyOp {
    IphoneConfig {
        config: AvccConfigExtended,
    },
    IphoneFrame {
        frame: EncodedVideoFrame,
        handle: AirPlayReceiverHandleRef,
        consumed: oneshot::Sender<()>,
    },
    IphoneStreamStart {
        handle: AirPlayReceiverHandleRef,
    },
    IphoneStreamFinish,
}

/// Shared control for one upstream video stream. Each selected output gets
/// its own channel; no standby frames or obsolete channel are retained.
#[derive(Clone)]
pub(super) struct ScreenRoute(Arc<Mutex<RouteState>>);

struct RouteState {
    handle: Option<AirPlayReceiverHandleRef>,
    active: Option<Attachment>,
    latest_config: Option<AvccConfigExtended>,
    switchable: bool,
}

struct Attachment {
    channel: mpsc::UnboundedSender<ScreenProxyOp>,
    // Dropping this sender cancels any wait for an old frame acknowledgement.
    lifetime: watch::Sender<()>,
    needs_keyframe: bool,
}

impl ScreenRoute {
    fn new(handle: AirPlayReceiverHandleRef, switchable: bool) -> Self {
        Self(Arc::new(Mutex::new(RouteState {
            handle: Some(handle), active: None, latest_config: None, switchable,
        })))
    }

    fn attach_channel(&self, channel: mpsc::UnboundedSender<ScreenProxyOp>) -> RtspResult<()> {
        let mut state = self.0.lock().unwrap();
        let handle = state.handle.clone().ok_or(RtspError::Closed)?;
        if state.active.is_some() {
            return Err(RtspError::UnexpectedState("screen route already attached".into()));
        }
        let _ = channel.unbounded_send(ScreenProxyOp::IphoneStreamStart { handle });
        if let Some(config) = state.latest_config.clone() {
            let _ = channel.unbounded_send(ScreenProxyOp::IphoneConfig { config });
        }
        state.active = Some(Attachment {
            channel,
            lifetime: watch::channel(()).0,
            needs_keyframe: state.switchable,
        });
        Ok(())
    }

    /// The owner must discard the previous receiver when detaching and
    /// request a fresh keyframe for this display when attaching.
    #[allow(dead_code)]
    pub(super) fn attach(&self) -> RtspResult<mpsc::UnboundedReceiver<ScreenProxyOp>> {
        let (tx, rx) = mpsc::unbounded();
        self.attach_channel(tx)?;
        Ok(rx)
    }

    /// Synchronously stop publishing into this epoch. A previously enqueued
    /// frame belongs to the old receiver, which the owner must discard.
    #[allow(dead_code)]
    pub(super) fn detach(&self) {
        self.0.lock().unwrap().active.take();
    }

    fn close(&self) {
        let mut state = self.0.lock().unwrap();
        if let Some(active) = state.active.take() {
            let _ = active.channel.unbounded_send(ScreenProxyOp::IphoneStreamFinish);
        }
        state.latest_config.take();
        state.handle.take();
    }
}

pub struct ScreenProxy {
    route: ScreenRoute,
}

impl ScreenProxy {
    const FRAME_CONSUMED_TIMEOUT: Duration = Duration::from_millis(500);
    // Standby retains only one codec configuration, never a video frame.
    const MAX_STANDBY_CONFIG_BYTES: usize = 256 * 1024;

    pub fn new(handle: AirPlayReceiverHandleRef) -> (Self, mpsc::UnboundedReceiver<ScreenProxyOp>) {
        let channel = mpsc::unbounded();
        (Self::with_channel(handle, channel.0), channel.1)
    }

    pub fn with_channel(handle: AirPlayReceiverHandleRef, tx: mpsc::UnboundedSender<ScreenProxyOp>) -> Self {
        let route = ScreenRoute::new(handle, false);
        route.attach_channel(tx).expect("new screen route");
        Self { route }
    }

    /// Private candidate only. Legacy screen setup continues to use new().
    #[allow(dead_code)]
    pub(super) fn new_switchable(handle: AirPlayReceiverHandleRef) -> (Self, ScreenRoute) {
        let route = ScreenRoute::new(handle, true);
        (Self { route: route.clone() }, route)
    }
}

impl Drop for ScreenProxy {
    fn drop(&mut self) {
        self.route.close();
    }
}

#[async_trait]
impl ScreenReceiverSink for ScreenProxy {
    async fn init(&mut self) -> RtspResult<()> {
        Ok(())
    }

    async fn set_avcc_config(&mut self, config: AvccConfigExtended) -> RtspResult<()> {
        let mut state = self.route.0.lock().unwrap();
        if state.switchable {
            if config.avcc.sps_pps.len() > Self::MAX_STANDBY_CONFIG_BYTES {
                return Err(RtspError::UnexpectedState("oversize standby codec config".into()));
            }
            state.latest_config = Some(config.clone());
            if let Some(active) = state.active.as_mut() { active.needs_keyframe = true; }
        }
        if let Some(active) = state.active.as_ref() {
            let _ = active.channel.unbounded_send(ScreenProxyOp::IphoneConfig { config });
        }
        Ok(())
    }

    async fn process_frame(&mut self, frame: EncodedVideoFrame) -> RtspResult<()> {
        let (mut lifetime, consumed) = {
            let mut state = self.route.0.lock().unwrap();
            let Some(handle) = state.handle.clone() else { return Ok(()); };
            let Some(active) = state.active.as_mut() else { return Ok(()); };
            if active.needs_keyframe && !frame.is_known_keyframe() { return Ok(()); }
            let (sent, consumed) = oneshot::channel();
            if active.channel.unbounded_send(ScreenProxyOp::IphoneFrame {
                frame, handle, consumed: sent,
            }).is_err() { return Ok(()); }
            active.needs_keyframe = false;
            (active.lifetime.subscribe(), consumed)
        };
        // Do not hold the route lock across acknowledgement. Detach cancels
        // the old wait even if a new channel has already been installed.
        tokio::select! {
            biased;
            _ = lifetime.changed() => Ok(()),
            result = timeout(Self::FRAME_CONSUMED_TIMEOUT, consumed) => {
                match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => {
                        warn!("ScreenProxy frame consumer dropped without ack");
                        Err(RtspError::Closed)
                    }
                    Err(_) => {
                        warn!("ScreenProxy frame consumer timeout after {:?}", Self::FRAME_CONSUMED_TIMEOUT);
                        Err(RtspError::Timeout)
                    }
                }
            }
        }
    }
}

impl AsyncShutdown for ScreenProxy {}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::{
        carplay_rx::sink::AirPlayReceiverHandleImpl,
        clock::TimingServer,
        video::AvccConfig,
    };
    use futures::{FutureExt, StreamExt};

    fn config(marker: u8) -> AvccConfigExtended {
        AvccConfigExtended {
            hevc: false,
            avcc: AvccConfig { nal_size_len: 4, sps_pps: vec![marker] },
            video_latency: Duration::ZERO,
            width: 800,
            height: 480,
            respect_timestamps: false,
            view_rect: None,
        }
    }

    fn frame(keyframe: bool) -> EncodedVideoFrame {
        EncodedVideoFrame {
            pts: std::time::Instant::now().into(),
            width: 800,
            height: 480,
            data: Default::default(),
            config: None,
            nal_offsets: None,
            is_keyframe: Some(keyframe),
            header_buf: Default::default(),
            chacha_tag_buf: Default::default(),
        }
    }

    #[tokio::test]
    async fn switchable_screen_discards_standby_and_cancels_old_ack() {
        let (_, clock) = TimingServer::new();
        let (tasks, _tasks_rx) = mpsc::unbounded();
        let (close, _close_rx) = mpsc::channel(1);
        let handle = Arc::new(AirPlayReceiverHandleImpl::new(None, clock, tasks, "lo", false, close));
        let (mut screen, route) = ScreenProxy::new_switchable(handle);

        screen.set_avcc_config(config(1)).await.unwrap();
        screen.process_frame(frame(true)).await.unwrap();
        screen.set_avcc_config(config(2)).await.unwrap();

        let mut old = route.attach().unwrap();
        assert!(route.attach().is_err());
        assert!(matches!(old.next().await, Some(ScreenProxyOp::IphoneStreamStart { .. })));
        assert!(matches!(old.next().await, Some(ScreenProxyOp::IphoneConfig { config: c }) if c == config(2)));
        screen.process_frame(frame(false)).await.unwrap();
        assert!(old.next().now_or_never().is_none());

        // A frame already delivered to the old owner has no acknowledgement.
        // Detach must cancel the wait rather than timing out the phone.
        let (result, (new, old_ack, old)) = tokio::join!(
            screen.process_frame(frame(true)),
            async {
                let Some(ScreenProxyOp::IphoneFrame { consumed, .. }) = old.next().await else {
                    panic!("expected old frame");
                };
                route.detach();
                let next = route.attach().unwrap();
                // Keep BOTH the old receiver and acknowledgement alive
                // until the upstream call completes: only detach can wake it.
                (next, consumed, old)
            }
        );
        result.unwrap();
        assert!(old_ack.send(()).is_err(), "old frame wait must already be cancelled");
        drop(old);
        let mut new = new;
        assert!(matches!(new.next().await, Some(ScreenProxyOp::IphoneStreamStart { .. })));
        assert!(matches!(new.next().await, Some(ScreenProxyOp::IphoneConfig { config: c }) if c == config(2)));
        screen.process_frame(frame(false)).await.unwrap();
        assert!(new.next().now_or_never().is_none());
        let (result, ()) = tokio::join!(
            screen.process_frame(frame(true)),
            async {
                let Some(ScreenProxyOp::IphoneFrame { consumed, .. }) = new.next().await else {
                    panic!("expected new frame");
                };
                consumed.send(()).unwrap();
            }
        );
        result.unwrap();
        route.detach();
        drop(new);
        drop(screen);
        assert!(route.attach().is_err());
    }
}
