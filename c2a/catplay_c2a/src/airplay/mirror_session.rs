//! Bind native framing, per-connection media processing and revocable
//! display ownership. The control plane must have authenticated the peer
//! and bound the accepted media socket to that connection before creation.
use super::{Authority, Error, Invalidation, MirrorDecoder, MirrorRecord, SessionConfig, TimedFrame, VideoSession};
use std::time::{Duration, Instant};

/// Adapter to the authenticated connection's negotiated media cipher and
/// synchronized clock. The implementation must own continuous cipher
/// state, must not silently accept plaintext or downgrade authentication,
/// and must never synthesize a clock from arrival time.
/// No key exchange, identity verification or decryption implementation
/// is supplied by this module.
pub trait MirrorMedia {
    fn decrypt_picture(&mut self, payload: &mut [u8]) -> Result<(), Error>;
    fn presentation_time(&mut self, sender_timestamp: u64, now: Instant) -> Result<Instant, Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum MirrorEvent {
    Pending,
    Configured,
    PictureQueued,
    PictureDropped,
    Heartbeat,
    ReportDiscarded,
    Suspended,
}

/// A single connection generation. The owner must serialize these calls
/// with the actual output transport, tick independently of incoming media,
/// and apply a terminal transport-reset outcome before a new generation.
/// No live socket or vehicle permission provider is installed here.
pub struct NativeMirrorSession<M: MirrorMedia> {
    epoch: u64,
    decoder: MirrorDecoder,
    video: VideoSession,
    media: Option<M>,
}

impl<M: MirrorMedia> NativeMirrorSession<M> {
    pub fn new(config: SessionConfig, authority: Authority, now: Instant, media: M, partial_timeout: Duration) -> Result<Self, Error> {
        Ok(Self {
            epoch: authority.epoch,
            decoder: MirrorDecoder::new(config.ingress, partial_timeout)?,
            video: VideoSession::new_native(config, authority, now)?,
            media: Some(media),
        })
    }

    pub fn terminal(&self) -> Option<Invalidation> {
        self.video.terminal()
    }

    pub fn revoke(&mut self) -> Invalidation {
        self.decoder.invalidate();
        self.media.take();
        self.video.revoke()
    }

    fn check<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if result.is_err() {
            self.revoke();
        }
        result
    }

    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        let result = self.video.tick(now).and_then(|()| self.decoder.tick(now));
        self.check(result)
    }

    pub fn update_authority(&mut self, authority: Authority, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        // An unrelated old generation should not revoke this one.
        if authority.epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = self.video.update_authority(authority, now);
        self.check(result)
    }

    /// Feed at most one record. The owner must cap its read chunks and
    /// handle unconsumed bytes on subsequent calls. A suspension is a
    /// terminal event, even when followed by more bytes in this read.
    pub fn feed(&mut self, input: &[u8], now: Instant) -> Result<(usize, MirrorEvent), Error> {
        self.tick(now)?;
        let result = self.feed_inner(input, now);
        self.check(result)
    }

    fn feed_inner(&mut self, input: &[u8], now: Instant) -> Result<(usize, MirrorEvent), Error> {
        let (used, record) = self.decoder.feed(input, now)?;
        let event = match record {
            None => MirrorEvent::Pending,
            Some(MirrorRecord::Configuration { avcc, .. }) => {
                self.video.configure_native(self.epoch, &avcc, now)?;
                MirrorEvent::Configured
            }
            Some(MirrorRecord::EncryptedPicture {
                raw_timestamp,
                mut payload,
                ..
            }) => {
                let media = self.media.as_mut().ok_or(Error::Epoch)?;
                // No hint bit is trusted as codec syntax or authorization.
                // Clock failure terminates the entire generation, not just
                // the picture: never resume a partially consumed cipher.
                let pts = media.presentation_time(raw_timestamp, now)?;
                media.decrypt_picture(&mut payload)?;
                if self.video.push_native(self.epoch, payload, pts, now)? {
                    MirrorEvent::PictureQueued
                } else {
                    MirrorEvent::PictureDropped
                }
            }
            Some(MirrorRecord::Heartbeat) => MirrorEvent::Heartbeat,
            Some(MirrorRecord::Report { .. }) => MirrorEvent::ReportDiscarded,
            Some(MirrorRecord::Suspended) => {
                self.revoke();
                MirrorEvent::Suspended
            }
        };
        Ok((used, event))
    }

    /// EOF always revokes, including at a clean record boundary.
    pub fn finish(&mut self) -> Result<(), Error> {
        let result = self.decoder.finish();
        self.revoke();
        result
    }

    pub fn take(&mut self, now: Instant) -> Result<Option<TimedFrame>, Error> {
        self.tick(now)?;
        let result = self.video.take(now);
        self.check(result)
    }

    pub fn check_write(&mut self, epoch: u64, pts: Instant, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        let result = self.video.check_write(epoch, pts, now);
        self.check(result)
    }

    /// Accounting only: does not reauthorize the source.
    pub fn acknowledge_release(&mut self, epoch: u64, pts: Instant) -> Result<(), Error> {
        self.video.acknowledge_release(epoch, pts)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Eligibility,
        native::tests::{config, picture},
    };
    use super::*;
    use std::{cell::Cell, rc::Rc};

    // Deliberately synthetic, not an AirPlay cipher. The test proves
    // that only complete encrypted picture bodies reach the adapter
    // and that partial failure destroys that adapter.
    struct MockMedia {
        base: Instant,
        calls: Rc<Cell<usize>>,
        drops: Rc<Cell<usize>>,
        synchronized: bool,
        fail_decrypt: bool,
    }
    impl Drop for MockMedia {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }
    impl MirrorMedia for MockMedia {
        fn decrypt_picture(&mut self, payload: &mut [u8]) -> Result<(), Error> {
            self.calls.set(self.calls.get() + 1);
            if self.fail_decrypt {
                return Err(Error::Nal);
            }
            for b in payload {
                *b ^= 0xA5;
            }
            Ok(())
        }
        fn presentation_time(&mut self, timestamp: u64, _: Instant) -> Result<Instant, Error> {
            if !self.synchronized {
                return Err(Error::Clock);
            }
            self.base
                .checked_add(Duration::from_millis(timestamp))
                .ok_or(Error::Clock)
        }
    }
    fn authority(now: Instant) -> Authority {
        Authority {
            epoch: 7,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        }
    }
    fn setup(now: Instant) -> (NativeMirrorSession<MockMedia>, Rc<Cell<usize>>, Rc<Cell<usize>>) {
        let calls = Rc::new(Cell::new(0));
        let drops = Rc::new(Cell::new(0));
        let media = MockMedia {
            base: now,
            calls: calls.clone(),
            drops: drops.clone(),
            synchronized: true,
            fail_decrypt: false,
        };
        (
            NativeMirrorSession::new(SessionConfig::default(), authority(now), now, media, Duration::from_millis(100)).unwrap(),
            calls,
            drops,
        )
    }
    fn wire(kind: [u8; 4], timestamp: u64, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0; 128];
        v[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        v[4..8].copy_from_slice(&kind);
        v[8..16].copy_from_slice(&timestamp.to_le_bytes());
        v.extend(payload);
        v
    }
    fn picture_wire(kind: u8, ts: u64) -> Vec<u8> {
        let encrypted: Vec<_> = picture(kind, 4).into_iter().map(|b| b ^ 0xA5).collect();
        // Intentionally send a wrong hint to prove actual slice validation.
        wire([0, 0, 0, 0], ts, &encrypted)
    }
    fn stage(s: &mut NativeMirrorSession<MockMedia>, now: Instant) {
        assert_eq!(
            s.feed(&wire([1, 0, 0x16, 1], 0, &config(4)), now)
                .unwrap()
                .1,
            MirrorEvent::Configured
        );
    }
    #[test]
    fn partial_encrypted_record_to_validated_picture_and_release() {
        let now = Instant::now();
        let (mut s, calls, _) = setup(now);
        stage(&mut s, now);
        assert_eq!(calls.get(), 0);
        let r = picture_wire(5, 10);
        assert_eq!(s.feed(&r[..129], now).unwrap(), (129, MirrorEvent::Pending));
        assert_eq!(calls.get(), 0);
        assert_eq!(s.feed(&r[129..], now).unwrap().1, MirrorEvent::PictureQueued);
        assert_eq!(calls.get(), 1);
        let f = s.take(now).unwrap().unwrap();
        assert!(f.frame.is_keyframe());
        assert_eq!(f.pts, now + Duration::from_millis(10));
        s.check_write(7, f.pts, now).unwrap();
        let pts = f.pts;
        drop(f);
        s.acknowledge_release(7, pts).unwrap();
        assert!(s.take(now).unwrap().is_none());
    }
    #[test]
    fn suspension_revokes_inflight_and_drops_cipher() {
        let now = Instant::now();
        let (mut s, calls, drops) = setup(now);
        stage(&mut s, now);
        s.feed(&picture_wire(5, 0), now).unwrap();
        let f = s.take(now).unwrap().unwrap();
        let mut r = wire([1, 0, 0x56, 1], 0, &[1; 30]);
        r.extend(picture_wire(1, 33));
        assert_eq!(s.feed(&r, now).unwrap(), (128, MirrorEvent::Suspended));
        assert_eq!(s.terminal(), Some(Invalidation::TransportResetRequired));
        assert_eq!(drops.get(), 1);
        assert!(s.feed(&r[128..], now).is_err());
        assert!(s.check_write(7, f.pts, now).is_err());
        assert_eq!(calls.get(), 1);
    }
    #[test]
    fn clock_or_cipher_failure_destroys_generation() {
        for bad_clock in [true, false] {
            let now = Instant::now();
            let (mut s, calls, drops) = setup(now);
            stage(&mut s, now);
            s.media.as_mut().unwrap().synchronized = !bad_clock;
            s.media.as_mut().unwrap().fail_decrypt = !bad_clock;
            assert!(s.feed(&picture_wire(5, 0), now).is_err());
            assert_eq!(calls.get(), usize::from(!bad_clock));
            assert_eq!(drops.get(), 1);
            assert_eq!(s.terminal(), Some(Invalidation::Discarded));
            assert!(s.feed(&picture_wire(5, 0), now).is_err());
        }
    }
    #[test]
    fn idle_partial_deadline_revokes_and_clean_eof_also_revokes() {
        let now = Instant::now();
        let (mut s, _, drops) = setup(now);
        s.feed(&[0], now).unwrap();
        assert_eq!(s.tick(now + Duration::from_millis(100)), Err(Error::Clock));
        assert_eq!(drops.get(), 1);
        let (mut s, _, drops) = setup(now);
        assert_eq!(s.finish(), Ok(()));
        assert_eq!(s.terminal(), Some(Invalidation::Discarded));
        assert_eq!(drops.get(), 1);
    }
    #[test]
    fn stale_authority_and_reports_cannot_extend_lease() {
        let now = Instant::now();
        let (mut s, calls, drops) = setup(now);
        let report = wire([5, 0, 0, 0], 0, &[42; 30]);
        assert_eq!(s.feed(&report, now).unwrap().1, MirrorEvent::ReportDiscarded);
        let mut a = authority(now);
        a.epoch = 6;
        assert_eq!(s.update_authority(a, now), Err(Error::Epoch));
        assert_eq!(s.terminal(), None);
        assert_eq!(s.tick(now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(calls.get(), 0);
        assert_eq!(drops.get(), 1);
    }
}
