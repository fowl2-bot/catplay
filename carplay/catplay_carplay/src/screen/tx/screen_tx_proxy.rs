use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use catplay_util::{event_select, notify::Notify};
use log::debug;

use crate::{
    screen::tx::{
        screen_tx_session::ScreenTransmitOp,
        screen_tx_sink::{ScreenTransmitError, ScreenTransmitSink},
    },
    video::{AvccConfigExtended, EncodedVideoFrame},
};
pub struct ScreenTransmitProxy {
    stream_latency: Duration,

    queue: Arc<Mutex<VecDeque<ScreenTransmitOp>>>,
    closed: Arc<Mutex<bool>>,
    notify_frame_added: Notify,
    notify_frame_consumed: Notify,
    max_queued_frames: usize,
    pending_config: Option<AvccConfigExtended>,

    needs_keyframe: bool,
}

impl ScreenTransmitProxy {
    pub fn new(
        stream_latency: Duration,
        queue: Arc<Mutex<VecDeque<ScreenTransmitOp>>>,
        closed: Arc<Mutex<bool>>,
        notify_frame_added: Notify,
        notify_frame_consumed: Notify,
        max_queue: usize,
    ) -> Self {
        Self {
            stream_latency,
            queue,
            closed,
            notify_frame_added,
            notify_frame_consumed,
            max_queued_frames: max_queue,
            pending_config: None,
            needs_keyframe: true,
        }
    }

    /// The next source must establish its own configuration and reference chain.
    /// Previously queued pictures remain in order; this never purges wire data.
    pub fn reset_reference_chain(&mut self) {
        self.pending_config = None;
        self.needs_keyframe = true;
    }
}

impl ScreenTransmitSink for ScreenTransmitProxy {
    fn stream_latency(&self) -> Duration {
        self.stream_latency
    }

    fn queue_len(&self) -> usize {
        let ops = self.queue.lock().unwrap();
        ops.iter().filter(|op| op.is_frame()).count()
    }

    fn queue_max(&self) -> usize {
        self.max_queued_frames
    }

    fn is_full(&self) -> bool {
        self.queue_len() >= self.queue_max()
    }

    fn is_closed(&self) -> bool {
        *self.closed.lock().unwrap()
    }

    fn push_avcc_config(&mut self, config: AvccConfigExtended) -> Result<(), ScreenTransmitError> {
        let closed = self.closed.lock().unwrap();
        if *closed {
            return Err(ScreenTransmitError::Closed);
        }

        if self.pending_config.as_ref() != Some(&config) {
            // Stage configuration until its independently decodable picture can
            // be committed. A cancelled submission must not send config alone.
            self.pending_config = Some(config);
            self.needs_keyframe = true;
        }

        Ok(())
    }

    fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
    }

    async fn push_frame(&mut self, frame: EncodedVideoFrame) -> Result<(), (ScreenTransmitError, EncodedVideoFrame)> {
        if *self.closed.lock().unwrap() {
            return Err((ScreenTransmitError::Closed, frame));
        }

        if let Some(config) = frame.config.clone()
            && let Err(err) = self.push_avcc_config(config)
        {
            return Err((err, frame));
        }

        if self.pending_config.is_none() {
            return Err((ScreenTransmitError::NotConfigured, frame));
        }

        if self.needs_keyframe && !frame.is_known_keyframe() {
            return Err((ScreenTransmitError::NeedsKeyframe, frame));
        }

        let send_config = self.needs_keyframe;
        loop {
            {
                let closed = self.closed.lock().unwrap();
                if *closed {
                    return Err((ScreenTransmitError::Closed, frame));
                }
                let mut ops = self.queue.lock().unwrap();
                if ops.iter().filter(|op| op.is_frame()).count() < self.max_queued_frames {
                    if send_config {
                        let config = self.pending_config.as_ref().expect("configuration checked").clone();
                        ops.push_back(ScreenTransmitOp::Configure(config));
                    }
                    ops.push_back(ScreenTransmitOp::Frame(frame));
                    self.needs_keyframe = false;
                    self.notify_frame_added.notify();
                    return Ok(());
                }
            }
            // If the caller drops this pending future, its picture never enters
            // the chain. Require another random-access picture on the next call.
            // If this future resumes, the original picture can still be committed.
            self.needs_keyframe = true;
            event_select!(self.notify_frame_consumed);
        }
    }
}

impl Drop for ScreenTransmitProxy {
    fn drop(&mut self) {
        debug!("Screen transmitter was dropped!");
        // self.queue.lock().unwrap().push_back(ScreenTransmitOp::TransmitterDropped);
        self.notify_frame_added.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::AvccConfig;
    use bytes::BytesMut;
    use futures::FutureExt;
    use std::time::Instant;

    fn proxy(capacity: usize) -> (ScreenTransmitProxy, Arc<Mutex<VecDeque<ScreenTransmitOp>>>) {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let proxy = ScreenTransmitProxy::new(
            Duration::ZERO, queue.clone(), Arc::new(Mutex::new(false)),
            Notify::new(), Notify::new(), capacity,
        );
        (proxy, queue)
    }

    fn config(width: u32) -> AvccConfigExtended {
        AvccConfigExtended {
            hevc: false,
            avcc: AvccConfig { nal_size_len: 4, sps_pps: vec![0, 0, 0, 1, 0x67] },
            video_latency: Duration::ZERO, width, height: 480, respect_timestamps: true, view_rect: None,
        }
    }

    fn frame(width: u32, key: bool) -> EncodedVideoFrame {
        EncodedVideoFrame {
            pts: Instant::now().into(),
            width, height: 480,
            data: BytesMut::from(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }][..]),
            config: Some(config(width)), nal_offsets: None, is_keyframe: Some(key),
            header_buf: BytesMut::new(), chacha_tag_buf: BytesMut::new(),
        }
    }

    #[tokio::test]
    async fn configuration_and_source_boundaries_require_keyframes() {
        let (mut sink, queue) = proxy(8);
        assert!(matches!(sink.push_frame(frame(800, false)).await, Err((ScreenTransmitError::NeedsKeyframe, _))));
        assert!(queue.lock().unwrap().is_empty());
        sink.push_frame(frame(800, true)).await.unwrap();
        sink.push_frame(frame(800, false)).await.unwrap();
        assert_eq!(queue.lock().unwrap().len(), 3);
        assert!(matches!(sink.push_frame(frame(640, false)).await, Err((ScreenTransmitError::NeedsKeyframe, _))));
        assert_eq!(queue.lock().unwrap().len(), 3);
        sink.push_frame(frame(640, true)).await.unwrap();
        sink.reset_reference_chain();
        assert!(matches!(sink.push_frame(frame(640, false)).await, Err((ScreenTransmitError::NeedsKeyframe, _))));
        sink.push_frame(frame(640, true)).await.unwrap();
        let ops = queue.lock().unwrap();
        let kinds: Vec<_> = ops.iter().map(|op| match op {
            ScreenTransmitOp::Configure(c) => (c.width, 0),
            ScreenTransmitOp::Frame(f) => (f.width, if f.is_known_keyframe() { 1 } else { 2 }),
            _ => unreachable!(),
        }).collect();
        assert_eq!(kinds, [(800,0),(800,1),(800,2),(640,0),(640,1),(640,0),(640,1)]);
    }

    #[tokio::test]
    async fn cancelled_full_queue_submission_does_not_commit_config() {
        let (mut sink, queue) = proxy(1);
        sink.push_frame(frame(800, true)).await.unwrap();
        assert!(sink.is_full());
        assert!(sink.push_frame(frame(640, true)).now_or_never().is_none());
        assert!(sink.needs_keyframe());
        assert_eq!(queue.lock().unwrap().len(), 2);
        queue.lock().unwrap().clear();
        assert!(matches!(sink.push_frame(frame(640, false)).await, Err((ScreenTransmitError::NeedsKeyframe, _))));
        sink.push_frame(frame(640, true)).await.unwrap();
        assert_eq!(queue.lock().unwrap().len(), 2);
        // Even a cancelled delta in the same config loses continuity.
        assert!(sink.push_frame(frame(640, false)).now_or_never().is_none());
        queue.lock().unwrap().clear();
        assert!(matches!(sink.push_frame(frame(640, false)).await, Err((ScreenTransmitError::NeedsKeyframe, _))));
    }

    #[tokio::test]
    async fn resumed_full_queue_submission_preserves_continuity() {
        let (mut sink, queue) = proxy(1);
        let consumed = sink.notify_frame_consumed.clone();
        sink.push_frame(frame(800, true)).await.unwrap();
        {
            let mut pending = Box::pin(sink.push_frame(frame(800, false)));
            assert!(futures::poll!(pending.as_mut()).is_pending());
            assert_eq!(queue.lock().unwrap().len(), 2);
            queue.lock().unwrap().clear();
            consumed.notify();
            pending.await.unwrap();
        }
        assert!(!sink.needs_keyframe());
        {
            let ops = queue.lock().unwrap();
            assert_eq!(ops.len(), 1);
            assert!(matches!(&ops[0], ScreenTransmitOp::Frame(f) if !f.is_known_keyframe()));
        }
        {
            let mut pending = Box::pin(sink.push_frame(frame(640, true)));
            assert!(futures::poll!(pending.as_mut()).is_pending());
            assert_eq!(queue.lock().unwrap().len(), 1);
            queue.lock().unwrap().clear();
            consumed.notify();
            pending.await.unwrap();
        }
        let ops = queue.lock().unwrap();
        assert_eq!(ops.len(), 2);
        assert!(matches!(&ops[0], ScreenTransmitOp::Configure(c) if c.width == 640));
        assert!(matches!(&ops[1], ScreenTransmitOp::Frame(f) if f.is_known_keyframe()));
    }

    #[tokio::test]
    async fn explicit_config_is_staged_and_equal_config_is_noop() {
        let (mut sink, queue) = proxy(4);
        sink.push_avcc_config(config(800)).unwrap();
        assert!(queue.lock().unwrap().is_empty());
        sink.push_frame(frame(800, true)).await.unwrap();
        sink.push_avcc_config(config(800)).unwrap();
        assert!(!sink.needs_keyframe());
        sink.push_frame(frame(800, false)).await.unwrap();
        assert_eq!(queue.lock().unwrap().len(), 3);
    }
}
