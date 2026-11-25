//! Bounded local-only port to the serialized CarManager owner. The
//! caller must be a trusted vehicle/display evidence provider; this
//! interface is never an HTTP, phone, or user-supplied parking signal.
use crate::{
    airplay::{AuthorityReader, Error, SessionConfig},
    airplay_adapter::H264Capabilities,
};
use catplay_carplay::carplay_rx::sink::VerifiedMirrorTransport;
use catplay_util::{mpsc, oneshot};
use std::time::Duration;

pub struct MirrorAdmission {
    pub transport: VerifiedMirrorTransport,
    pub authority: AuthorityReader,
    pub config: SessionConfig,
    pub capabilities: H264Capabilities,
    pub latency: Duration,
}
pub(crate) enum MirrorOwnerRequest {
    Admit(Box<MirrorAdmission>, oneshot::Sender<Result<(), Error>>),
    Restored(u64, oneshot::Sender<Result<(), Error>>),
    Revoke(oneshot::Sender<Result<(), Error>>),
}

/// Intentionally not Clone: only one trusted request producer, and a
/// small fixed queue. Authority updates use a sticky-revocation latest-value feed instead
/// of accumulating a backlog of permissions.
pub struct MirrorOwnerPort {
    sender: mpsc::Sender<MirrorOwnerRequest>,
}
impl MirrorOwnerPort {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<MirrorOwnerRequest>) {
        let (sender, receiver) = mpsc::channel(1);
        (Self { sender }, receiver)
    }
    pub fn try_admit(&mut self, admission: MirrorAdmission) -> Result<oneshot::Receiver<Result<(), Error>>, Error> {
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
