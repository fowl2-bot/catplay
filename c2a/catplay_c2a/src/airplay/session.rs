//! Compose the bounded ingress and handoff under a single-owner session.
//! This module consumes vehicle authority supplied by a trusted owner; it
//! cannot establish that the car is parked or owns the display by itself.
use super::{Error, HandoffQueue, Invalidation, Limits, NativeVideoIngress, StreamId, TimedFrame, VideoIngress};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    /// Trusted parked evidence AND explicit display ownership, with no override.
    Eligible,
    Unknown,
    Denied,
}

#[derive(Debug, Clone, Copy)]
pub struct Authority {
    pub epoch: u64,
    pub observed_at: Instant,
    pub eligibility: Eligibility,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    pub ingress: Limits,
    pub queue_frames: usize,
    pub queue_bytes: usize,
    pub latency: Duration,
    pub max_skew: Duration,
    pub authority_freshness: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            ingress: Limits::default(),
            queue_frames: 3,
            queue_bytes: 1024 * 1024,
            latency: Duration::from_millis(75),
            max_skew: Duration::from_millis(500),
            authority_freshness: Duration::from_millis(250),
        }
    }
}

/// One receiver generation; no automatic restart or resurrection.
/// All calls must be serialized by the actual screen owner. The owner must
/// tick even during idle periods, and enforce permission again at the actual
/// socket write boundary. It must act on terminal transport-reset status
/// before any subsequent generation is admitted. This is not a head-unit
/// blanking acknowledgment or a vehicle safety certification.
pub struct VideoSession {
    epoch: u64,
    freshness: Duration,
    observed_at: Instant,
    expires: Instant,
    last_now: Instant,
    ingress: Ingress,
    queue: HandoffQueue,
    terminal: Option<Invalidation>,
}

enum Ingress {
    Rtp(VideoIngress),
    Native(NativeVideoIngress),
}

impl Ingress {
    fn invalidate(&mut self) {
        match self {
            Self::Rtp(i) => i.invalidate(),
            Self::Native(i) => i.invalidate(),
        }
    }
}

impl VideoSession {
    pub fn new(stream: StreamId, config: SessionConfig, authority: Authority, now: Instant) -> Result<Self, Error> {
        let ingress = Ingress::Rtp(VideoIngress::new(
            authority.epoch,
            stream,
            config.ingress,
            config.latency,
            config.max_skew,
        )?);
        Self::with_ingress(config, authority, now, ingress)
    }

    /// Native mirroring uses synchronized timestamps supplied by the
    /// authenticated transport, not a second RTP-derived clock.
    pub fn new_native(config: SessionConfig, authority: Authority, now: Instant) -> Result<Self, Error> {
        let ingress = Ingress::Native(NativeVideoIngress::new(authority.epoch, config.ingress, config.max_skew)?);
        Self::with_ingress(config, authority, now, ingress)
    }

    fn with_ingress(config: SessionConfig, authority: Authority, now: Instant, ingress: Ingress) -> Result<Self, Error> {
        if config.authority_freshness.is_zero() || config.authority_freshness > Duration::from_secs(1) {
            return Err(Error::Permission);
        }
        let expires = Self::expiry(authority, config.authority_freshness, now)?;
        Ok(Self {
            epoch: authority.epoch,
            freshness: config.authority_freshness,
            observed_at: authority.observed_at,
            expires,
            last_now: now,
            ingress,
            queue: HandoffQueue::new(authority.epoch, config.queue_frames, config.queue_bytes, config.max_skew)?,
            terminal: None,
        })
    }

    fn expiry(a: Authority, freshness: Duration, now: Instant) -> Result<Instant, Error> {
        if a.eligibility != Eligibility::Eligible || a.observed_at > now {
            return Err(Error::Permission);
        }
        a.observed_at
            .checked_add(freshness)
            .filter(|e| *e > now)
            .ok_or(Error::Permission)
    }

    pub fn terminal(&self) -> Option<Invalidation> {
        self.terminal
    }
    pub fn retained_bytes(&self) -> usize {
        self.queue.retained_bytes()
    }

    pub fn revoke(&mut self) -> Invalidation {
        self.ingress.invalidate();
        let outcome = self.queue.invalidate();
        self.terminal = Some(outcome);
        outcome
    }

    /// Call on a timer independent of media and permission refresh.
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        if self.terminal.is_some() {
            return Err(Error::Epoch);
        }
        if now < self.last_now || now >= self.expires {
            self.revoke();
            return Err(Error::Permission);
        }
        self.last_now = now;
        Ok(())
    }

    pub fn update_authority(&mut self, a: Authority, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        // Ignore stale events from a previous session; they cannot renew it.
        if a.epoch != self.epoch {
            return Err(Error::Epoch);
        }
        // A denial, unknown or clock regression always fails closed.
        if a.observed_at < self.observed_at {
            self.revoke();
            return Err(Error::Permission);
        }
        match Self::expiry(a, self.freshness, now) {
            Ok(expires) => {
                self.observed_at = a.observed_at;
                self.expires = expires;
                Ok(())
            }
            Err(e) => {
                self.revoke();
                Err(e)
            }
        }
    }

    /// False means no complete picture was queued, not an error.
    pub fn push(&mut self, epoch: u64, packet: &[u8], now: Instant) -> Result<bool, Error> {
        self.tick(now)?;
        if epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = match &mut self.ingress {
            Ingress::Rtp(i) => i.push(epoch, packet, now),
            Ingress::Native(_) => Err(Error::Unsupported),
        };
        self.admit(result, now)
    }

    pub fn configure_native(&mut self, epoch: u64, record: &[u8], now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        if epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = match &mut self.ingress {
            Ingress::Native(i) => i.configure(epoch, record),
            Ingress::Rtp(_) => Err(Error::Unsupported),
        };
        if result.is_err() {
            self.revoke();
        }
        result
    }

    pub fn push_native(&mut self, epoch: u64, payload: Vec<u8>, pts: Instant, now: Instant) -> Result<bool, Error> {
        self.tick(now)?;
        if epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = match &mut self.ingress {
            Ingress::Native(i) => i.push_picture(epoch, payload, pts, now),
            Ingress::Rtp(_) => Err(Error::Unsupported),
        };
        self.admit(result, now)
    }

    fn admit(&mut self, result: Result<Option<TimedFrame>, Error>, now: Instant) -> Result<bool, Error> {
        match result {
            Ok(Some(frame)) => match self.queue.enqueue(frame, now) {
                Ok(()) => Ok(true),
                Err(e) => {
                    self.revoke();
                    Err(e)
                }
            },
            Ok(None) => Ok(false),
            // This channel is exclusively bound to the receiver. Unrelated
            // RTP here is a supervisor error, not normal multicast traffic.
            Err(e) => {
                self.revoke();
                Err(e)
            }
        }
    }

    pub fn take(&mut self, now: Instant) -> Result<Option<TimedFrame>, Error> {
        self.tick(now)?;
        match self.queue.take(now) {
            Ok(f) => Ok(f),
            Err(e) => {
                self.revoke();
                Err(e)
            }
        }
    }

    /// Check with the same owner immediately before actual writes.
    /// If permission cannot be checked atomically with that transport
    /// operation, the integration is not ready to send video.
    pub fn check_write(&mut self, epoch: u64, pts: Instant, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        match self.queue.check_inflight(epoch, pts, now) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.revoke();
                Err(e)
            }
        }
    }

    /// Releases memory accounting, even after revocation. Never grants
    /// permission or proves the head unit has cleared previous frames.
    pub fn acknowledge_release(&mut self, epoch: u64, pts: Instant) -> Result<(), Error> {
        self.queue.acknowledge_release(epoch, pts)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        h264::tests::fixture_nals,
        rtp::tests::{packet, stap},
    };
    use super::*;

    fn authority(now: Instant) -> Authority {
        Authority {
            epoch: 7,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        }
    }
    fn session(now: Instant) -> VideoSession {
        VideoSession::new(StreamId::new(42, 96).unwrap(), SessionConfig::default(), authority(now), now).unwrap()
    }
    fn fill(s: &mut VideoSession, now: Instant) {
        let n = fixture_nals();
        let start: Vec<_> = n
            .iter()
            .copied()
            .filter(|n| matches!(n[0] & 31, 7 | 8 | 5))
            .collect();
        assert!(!s.push(7, &packet(0, 0, true, &[0x41, 1]), now).unwrap());
        assert!(
            s.push(7, &packet(1, 3000, true, &stap(&start)), now)
                .unwrap()
        );
    }
    #[test]
    fn native_source_uses_same_expiring_ownership() {
        let now = Instant::now();
        let mut s = VideoSession::new_native(SessionConfig::default(), authority(now), now).unwrap();
        use super::super::native::tests::{config, picture};
        s.configure_native(7, &config(4), now).unwrap();
        assert!(s.push_native(7, picture(5, 4), now, now).unwrap());
        let f = s.take(now).unwrap().unwrap();
        s.check_write(7, f.pts, now).unwrap();
        assert_eq!(s.tick(now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(s.terminal(), Some(Invalidation::TransportResetRequired));
    }

    #[test]
    fn native_source_rejects_wrong_ingress_path() {
        let now = Instant::now();
        let mut s = VideoSession::new_native(SessionConfig::default(), authority(now), now).unwrap();
        assert_eq!(s.push(7, &packet(0, 0, true, &[0x41, 1]), now), Err(Error::Unsupported));
        assert_eq!(s.terminal(), Some(Invalidation::Discarded));
    }

    #[test]
    fn unknown_and_expired_authority_rejected_at_start() {
        let now = Instant::now();
        let mut a = authority(now);
        a.eligibility = Eligibility::Unknown;
        assert!(matches!(
            VideoSession::new(StreamId::new(42, 96).unwrap(), SessionConfig::default(), a, now),
            Err(Error::Permission)
        ));
        a = authority(now - Duration::from_secs(1));
        assert!(matches!(
            VideoSession::new(StreamId::new(42, 96).unwrap(), SessionConfig::default(), a, now),
            Err(Error::Permission)
        ));
    }
    #[test]
    fn idle_expiration_discards_queued_frames() {
        let now = Instant::now();
        let mut s = session(now);
        fill(&mut s, now);
        assert!(s.retained_bytes() > 0);
        assert_eq!(s.tick(now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(s.terminal(), Some(Invalidation::Discarded));
        assert_eq!(s.retained_bytes(), 0);
        assert!(s.take(now + Duration::from_millis(251)).is_err());
    }
    #[test]
    fn revoke_after_delivery_requires_transport_reset() {
        let now = Instant::now();
        let mut s = session(now);
        fill(&mut s, now);
        let f = s.take(now).unwrap().unwrap();
        let pts = f.pts;
        s.check_write(7, pts, now).unwrap();
        let mut a = authority(now + Duration::from_millis(1));
        a.eligibility = Eligibility::Denied;
        assert_eq!(s.update_authority(a, a.observed_at), Err(Error::Permission));
        assert_eq!(s.terminal(), Some(Invalidation::TransportResetRequired));
        assert!(s.check_write(7, pts, a.observed_at).is_err());
        assert!(
            s.update_authority(authority(a.observed_at), a.observed_at)
                .is_err()
        );
        drop(f);
        s.acknowledge_release(7, pts).unwrap();
        assert_eq!(s.retained_bytes(), 0);
        assert_eq!(s.terminal(), Some(Invalidation::TransportResetRequired));
    }
    #[test]
    fn renewal_does_not_allow_replaying_old_evidence() {
        let now = Instant::now();
        let mut s = session(now);
        let renewed = now + Duration::from_millis(200);
        s.update_authority(authority(renewed), renewed).unwrap();
        assert_eq!(s.update_authority(authority(now), renewed), Err(Error::Permission));
        assert_eq!(s.terminal(), Some(Invalidation::Discarded));
    }
    #[test]
    fn fresh_renewal_extends_only_before_expiry() {
        let now = Instant::now();
        let mut s = session(now);
        let renewed = now + Duration::from_millis(200);
        s.update_authority(authority(renewed), renewed).unwrap();
        s.tick(now + Duration::from_millis(300)).unwrap();
        let late = now + Duration::from_millis(450);
        assert_eq!(s.update_authority(authority(late), late), Err(Error::Permission));
    }
    #[test]
    fn invalid_write_identity_is_terminal() {
        let now = Instant::now();
        let mut s = session(now);
        fill(&mut s, now);
        let f = s.take(now).unwrap().unwrap();
        assert_eq!(s.check_write(6, f.pts, now), Err(Error::Epoch));
        assert_eq!(s.terminal(), Some(Invalidation::TransportResetRequired));
    }
}
