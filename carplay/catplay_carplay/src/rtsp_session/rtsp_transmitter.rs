use std::{
    collections::{BTreeMap, BTreeSet},
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use catplay_tokio::{CItem, TcpSession, TcpSink};
use catplay_tracing::{strace, tracer::SessionTracer};
use catplay_util::{AsyncShutdown, EventReconciler, EventSink, EventSleeper, EventToken, event_select, notify::Notify};
use log::{debug, warn};

use super::exchange_log::{is_feedback, request_level, response_level};
use crate::{
    cipher::AirPlayCipherSaltType,
    rtsp_frame::{RtspDrain, RtspError, RtspQueue, RtspResult},
    rtsp_transport::{AirPlayTransportCodec, RtspFrame},
};

const MAX_PENDING_FEEDBACK: usize = 16;

/// Unanswered `POST /feedback` requests, keyed by CSeq, kept so a non-200 response can repeat its request.
#[derive(Default)]
struct PendingFeedback {
    by_cseq: BTreeMap<u32, String>,
}

impl PendingFeedback {
    fn insert(&mut self, cseq: u32, request_dump: String) {
        self.by_cseq.insert(cseq, request_dump);
        if self.by_cseq.len() > MAX_PENDING_FEEDBACK {
            self.by_cseq.pop_first();
        }
    }

    fn take(&mut self, cseq: u32) -> Option<String> {
        self.by_cseq.remove(&cseq)
    }
}

pub struct RtspTransmitter<T: RtspTransmitterCallback> {
    rtsp_drain: RtspDrain,
    inner: Arc<Inner>,

    pending_init: Option<RtspTransmitterEvent>,
    /// Unanswered `POST /feedback` requests, to quiet their responses and repeat them on failure.
    pending_feedback: PendingFeedback,
    /// Requests whose payload is playback/stream-130 data; their responses are
    /// redacted in logs by CSeq.
    pending_sensitive: BTreeSet<u32>,

    callback: T,

    tracer: Option<SessionTracer>,
    peer_addr: Option<SocketAddr>,
    local_addr: Option<SocketAddr>,
}

struct Inner {
    pending_encrypt: Mutex<Option<[u8; 32]>>,
    pending_close: Mutex<bool>,
    pending_notify: Notify,
}

#[derive(Clone)]
pub struct RtspTransmitterHandle {
    inner: Arc<Inner>,
}

pub enum RtspTransmitterEvent {
    SetBindIp(SocketAddr),
    SetPeerIp(SocketAddr),

    Init { queue: RtspQueue, handle: RtspTransmitterHandle },

    Connected,
    ConnectionFailed,

    Encrypted { shared_secret: [u8; 32] },

    Eof(RtspError),
}

pub trait RtspTransmitterCallback:
    EventSink<RtspTransmitterEvent, ()> + EventSleeper + EventReconciler<Error = RtspError> + AsyncShutdown
{
}

impl RtspTransmitterHandle {
    fn new(inner: Arc<Inner>) -> Self {
        Self { inner }
    }

    pub fn encrypt(&self, key: [u8; 32]) {
        self.inner.pending_encrypt.lock().unwrap().replace(key);
        self.inner.pending_notify.notify();
    }

    pub fn close(&self) {
        *self.inner.pending_close.lock().unwrap() = true;
        self.inner.pending_notify.notify();
    }
}

impl<T: RtspTransmitterCallback> RtspTransmitter<T> {
    pub fn new(callback: T) -> Self {
        let (queue, drain) = RtspQueue::new();

        let inner = Arc::new(Inner {
            pending_encrypt: Mutex::new(None),
            pending_close: Mutex::new(false),
            pending_notify: Notify::new(),
        });
        let handle = RtspTransmitterHandle::new(inner.clone());

        RtspTransmitter {
            rtsp_drain: drain,
            inner,

            callback,
            pending_init: Some(RtspTransmitterEvent::Init { queue, handle }),
            pending_feedback: PendingFeedback::default(),
            pending_sensitive: BTreeSet::new(),
            tracer: None,
            local_addr: None,
            peer_addr: None,
        }
    }
}

#[async_trait]
impl<T: RtspTransmitterCallback> TcpSession for RtspTransmitter<T> {
    type Codec = AirPlayTransportCodec;
    type Error = RtspError;

    fn init_stream(&mut self, stream: &mut TcpStream) -> Result<(), Self::Error> {
        stream.set_nodelay(true)?;
        #[cfg(target_os = "linux")]
        std::os::linux::net::TcpStreamExt::set_quickack(stream, true)?;

        Ok(())
    }

    fn init_codec(&mut self) -> RtspResult<AirPlayTransportCodec> {
        Ok(AirPlayTransportCodec::new(false))
    }

    async fn reconcile(&mut self, sink: &mut dyn TcpSink<Self>) -> RtspResult<()> {
        // Encryption flow is a bit more complex than RtspReceiver side
        // However, this code is enough to establish a happens-before and ensure all pending requests go properly encrypted, since the callback

        let mut call_encrypted_event = None;

        if let Some(shared_secret) = self.inner.pending_encrypt.lock().unwrap().take() {
            debug!("Encrypting connection now");

            sink.codec_mut()
                .encrypt(AirPlayCipherSaltType::Control, shared_secret);
            call_encrypted_event.replace(shared_secret);
        }

        if let Some(shared_secret) = call_encrypted_event {
            self.callback
                .on_event(RtspTransmitterEvent::Encrypted { shared_secret })
                .await;
        }

        let out: Vec<_> = self
            .rtsp_drain
            .drain()
            .into_iter()
            .map(|req| req.into())
            .collect();
        for req in &out {
            if let Some(tracer) = self.tracer.as_ref()
                && let RtspFrame::Request(req) = req
            {
                let req_for_trace = req.clone();
                strace!(tracer, "Sending request: \n{}", req_for_trace);
            }

            if let RtspFrame::Request(req) = req {
                if req.payload_is_sensitive()
                    && let Some(cseq) = req.cseq
                {
                    self.pending_sensitive.insert(cseq);
                }
                if is_feedback(req)
                    && let Some(cseq) = req.cseq
                {
                    self.pending_feedback.insert(cseq, req.to_string());
                }
            }

            match req {
                RtspFrame::Request(inner) => log::log!(request_level(inner), "Sending request: \n{req}"),
                _ => warn!("Sending request: \n{req}"),
            }
        }

        sink.write(out)?;

        if *self.inner.pending_close.lock().unwrap() {
            return Err(RtspError::DisconnectNow);
        }

        self.callback.reconcile().await?;
        Ok(())
    }

    async fn on_msg(&mut self, _sink: &mut dyn TcpSink<Self>, msgs: CItem<Self::Codec>) -> RtspResult<()> {
        if self.tracer.is_none() && self.local_addr.is_some() && self.peer_addr.is_some() {
            self.tracer.replace(SessionTracer::new(format!(
                "rtsp_tx-{:?}-{:?}",
                self.peer_addr.unwrap(),
                self.local_addr.unwrap()
            )));
        }

        for msg in msgs {
            let RtspFrame::Response(resp) = msg else {
                return Err(RtspError::ProtocolViolationGeneric);
            };

            let response_sensitive = resp
                .cseq
                .is_some_and(|cseq| self.pending_sensitive.remove(&cseq));
            let mut resp = resp;
            if response_sensitive {
                resp.mark_sensitive();
            }

            #[cfg(feature = "tracing")]
            if let Some(tracer) = self.tracer.as_ref() {
                let resp_for_trace = resp.to_string();
                strace!(tracer, "Received response: \n{}", resp_for_trace);
            }

            let feedback_request = resp.cseq.and_then(|cseq| self.pending_feedback.take(cseq));
            let level = response_level(feedback_request.is_some(), resp.status);
            log::log!(level, "Received response: \n{resp}");
            // The request dump was quiet, so repeat it next to a failure.
            if let Some(request_dump) = feedback_request
                && level == log::Level::Warn
            {
                warn!("Failed request was: \n{request_dump}");
            }

            self.rtsp_drain.feed(resp);
        }

        Ok(())
    }

    async fn on_eof(&mut self, status: Option<RtspError>) {
        warn!("Observed EOF on transmitter: {status:?}");
        self.rtsp_drain.close();
        let _ = self
            .callback
            .on_event(RtspTransmitterEvent::Eof(status.unwrap_or(RtspError::Closed)))
            .await;
    }

    async fn on_connected(&mut self) -> RtspResult<()> {
        self.callback
            .on_event(self.pending_init.take().unwrap())
            .await;
        let _ = self
            .callback
            .on_event(RtspTransmitterEvent::Connected)
            .await;
        Ok(())
    }

    async fn on_peer_addr(&mut self, peer_addr: SocketAddr) -> Result<(), Self::Error> {
        debug!("peer_addr = {peer_addr}");
        self.peer_addr.replace(peer_addr);
        self.callback
            .on_event(RtspTransmitterEvent::SetPeerIp(peer_addr))
            .await;
        Ok(())
    }

    async fn on_local_addr(&mut self, local_addr: SocketAddr) -> Result<(), Self::Error> {
        debug!("local_addr = {local_addr}");
        self.local_addr.replace(local_addr);
        self.callback
            .on_event(RtspTransmitterEvent::SetBindIp(local_addr))
            .await;
        Ok(())
    }
}

impl<T: RtspTransmitterCallback> EventSleeper for RtspTransmitter<T> {
    async fn sleep(&mut self) -> Option<EventToken> {
        event_select!(self.callback, self.inner.pending_notify.clone(), self.rtsp_drain)
    }
}

impl<T: RtspTransmitterCallback> AsyncShutdown for RtspTransmitter<T> {
    async fn shutdown(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp_frame::HttpStatus;

    #[test]
    fn non_200_feedback_response_finds_its_request_and_eviction_is_bounded() {
        let mut pending = PendingFeedback::default();
        for cseq in 0..(MAX_PENDING_FEEDBACK as u32 + 1) {
            pending.insert(cseq, format!("POST /feedback cseq={cseq}"));
        }
        assert_eq!(pending.by_cseq.len(), MAX_PENDING_FEEDBACK);

        // The oldest entry (CSeq 0) is evicted; the newest remains.
        assert_eq!(pending.take(0), None);
        assert_eq!(pending.take(MAX_PENDING_FEEDBACK as u32).as_deref(), Some("POST /feedback cseq=16"));

        // A matched entry is consumed once, and a non-200 match is logged at WARN.
        let dump = pending.take(5).expect("CSeq 5 is still pending");
        assert_eq!(dump, "POST /feedback cseq=5");
        assert_eq!(pending.take(5), None);
        assert_eq!(response_level(true, HttpStatus::BadRequest), log::Level::Warn);
        assert_eq!(response_level(true, HttpStatus::Ok), log::Level::Trace);
    }
}
