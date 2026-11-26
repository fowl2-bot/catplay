//! Bounded local-only port to the serialized CarManager owner. The
//! caller must be a trusted vehicle/display evidence provider; this
//! interface is never an HTTP, phone, or user-supplied parking signal.
use crate::{
    airplay::{AuthorityReader, Error, SessionConfig},
    airplay_adapter::H264Capabilities,
};
use catplay_carplay::carplay_rx::sink::{VerifiedAudioTransport, VerifiedMirrorTransport};
use catplay_util::{mpsc, oneshot};
use std::time::{Duration, Instant};

pub struct MirrorAdmission {
    pub transport: VerifiedMirrorTransport,
    pub authority: AuthorityReader,
    pub config: SessionConfig,
    pub capabilities: H264Capabilities,
    pub latency: Duration,
    /// Optional companion; no audio activation before a post-SETUP
    /// evidence exchange with the trusted local timing provider.
    pub audio: Option<MirrorAudioAdmission>,
}
/// The provider receives one request only after the new car lease exists.
/// No public service or protocol-to-evidence adapter is installed.
pub struct MirrorAudioAdmission {
    pub transport: VerifiedAudioTransport,
    pub anchor_request: oneshot::Sender<AudioAnchorRequest>,
}
/// Raw negotiated metadata is not an authenticated sample-clock mapping.
/// This one-use capability is delivered exclusively to the trusted local
/// provider. Neither the request nor its response grants vehicle authority.
pub struct AudioAnchorRequest {
    pub epoch: u64,
    pub source_stream_id: u64,
    pub car_setup: catplay_carplay::msg::StreamDescriptionResponse,
    pub format: catplay_carplay::msg::AudioFormat,
    pub issued_at: Instant,
    pub deadline: Instant,
    pub reply: oneshot::Sender<Result<AudioAnchorEvidence, Error>>,
}
/// Explicit attestation by the trusted timing provider, NOT proof from
/// numeric timestamps alone. A future provider must establish actual
/// source RTP/SSRC and car sample-domain correspondence independently.
pub struct AudioAnchorEvidence {
    pub epoch: u64,
    pub source_stream_id: u64,
    pub car_stream_id: u64,
    pub observed_at: Instant,
    pub source_anchor: crate::airplay_audio::AudioAnchor,
    pub car_anchor: crate::airplay_audio_output::CarAudioAnchor,
    pub ssrc: u32,
}
pub(crate) enum MirrorOwnerRequest {
    Admit(Box<MirrorAdmission>, oneshot::Sender<Result<(), Error>>),
    Restored(u64, oneshot::Sender<Result<(), Error>>),
    Revoke(oneshot::Sender<Result<(), Error>>),
}

/// Cancellation latch for queued and in-flight setup. Owner drop or
/// explicit revoke denies later dispatch even if the feed is still fresh.
pub(crate) struct SetupFence(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl SetupFence {
    pub(crate) fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)))
    }
    pub(crate) fn predicate(
        &self,
        authority: AuthorityReader,
        control: catplay_carplay::carplay_rx::sink::MirrorControlTrust,
        epoch: u64,
    ) -> Box<dyn Fn() -> bool + Send + Sync + 'static> {
        let active = self.0.clone();
        Box::new(move || {
            active.load(std::sync::atomic::Ordering::Acquire)
                && control.valid()
                && authority
                    .current(std::time::Instant::now())
                    .is_ok_and(|a| a.epoch == epoch)
        })
    }
}
impl Drop for SetupFence {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Intentionally not Clone: only one trusted request producer, and a
/// small fixed queue. Authority updates use a sticky-revocation latest-value feed instead
/// of accumulating a backlog of permissions.
pub struct MirrorOwnerPort {
    sender: mpsc::Sender<MirrorOwnerRequest>,
    lifetime: std::sync::Arc<()>,
}
impl MirrorOwnerPort {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<MirrorOwnerRequest>) {
        let (sender, receiver) = mpsc::channel(1);
        (
            Self {
                sender,
                lifetime: std::sync::Arc::new(()),
            },
            receiver,
        )
    }
    pub fn try_admit(&mut self, admission: MirrorAdmission) -> Result<oneshot::Receiver<Result<(), Error>>, Error> {
        admission.authority.bind_owner(&self.lifetime)?;
        let (tx, rx) = oneshot::channel();
        self.sender
            .try_send(MirrorOwnerRequest::Admit(Box::new(admission), tx))
            .map_err(|_| Error::Budget)?;
        Ok(rx)
    }
    /// Must be an actual safe remote display restoration observation,
    /// not simply an RTSP teardown response.
    pub fn try_restored(&mut self, epoch: u64) -> Result<oneshot::Receiver<Result<(), Error>>, Error> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .try_send(MirrorOwnerRequest::Restored(epoch, tx))
            .map_err(|_| Error::Budget)?;
        Ok(rx)
    }
    pub fn try_revoke(&mut self) -> Result<oneshot::Receiver<Result<(), Error>>, Error> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .try_send(MirrorOwnerRequest::Revoke(tx))
            .map_err(|_| Error::Budget)?;
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_queue_is_bounded_and_nonclonable() {
        let (mut port, _owner) = MirrorOwnerPort::channel();
        let mut accepted = 0;
        for _ in 0..16 {
            if port.try_revoke().is_ok() {
                accepted += 1;
            }
        }
        // futures mpsc capacity plus the single sender reservation.
        assert!((1..=2).contains(&accepted));
    }
    #[test]
    fn dropped_owner_rejects_requests() {
        let (mut port, owner) = MirrorOwnerPort::channel();
        drop(owner);
        assert!(port.try_restored(1).is_err());
    }
}
