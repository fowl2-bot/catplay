//! Explicit exclusive display ownership transition. This tracks the
//! serialized owner's acknowledgments; it does not infer parking, focus,
//! or remote display clearing from connection state.
use super::{Authority, Eligibility, Error};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayPhase {
    Normal,
    DrainingNormal,
    AwaitingMirror,
    Mirroring,
    RestoreRequired,
}

pub struct DisplayOwnership {
    phase: DisplayPhase,
    epoch: u64,
    expires: Option<Instant>,
    observed: Option<Instant>,
    last_now: Option<Instant>,
}

impl Default for DisplayOwnership {
    fn default() -> Self {
        Self {
            phase: DisplayPhase::Normal,
            epoch: 0,
            expires: None,
            observed: None,
            last_now: None,
        }
    }
}

impl DisplayOwnership {
    const FRESHNESS: Duration = Duration::from_millis(250);

    pub fn phase(&self) -> DisplayPhase {
        self.phase
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn normal_allowed(&self) -> bool {
        self.phase == DisplayPhase::Normal
    }

    fn expiry(a: Authority, now: Instant) -> Result<Instant, Error> {
        if a.eligibility != Eligibility::Eligible || a.observed_at > now {
            return Err(Error::Permission);
        }
        let expires = a
            .observed_at
            .checked_add(Self::FRESHNESS)
            .ok_or(Error::Clock)?;
        if now >= expires {
            return Err(Error::Permission);
        }
        Ok(expires)
    }

    /// Caller has ensured there is no unaccounted normal SETUP in flight.
    /// Reserving blocks normal output immediately, before asynchronous
    /// teardown; it never itself authorizes the new mirror connection.
    pub fn reserve(&mut self, a: Authority, now: Instant) -> Result<(), Error> {
        if !self.normal_allowed() || a.epoch <= self.epoch {
            return Err(Error::Epoch);
        }
        let expires = Self::expiry(a, now)?;
        self.epoch = a.epoch;
        self.phase = DisplayPhase::DrainingNormal;
        self.expires = Some(expires);
        self.observed = Some(a.observed_at);
        self.last_now = Some(now);
        Ok(())
    }

    /// Must follow actual normal screen transport teardown/ack, not
    /// merely dropping a producer handle or clearing its queue.
    pub fn normal_drained(&mut self, epoch: u64, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        if epoch != self.epoch || self.phase != DisplayPhase::DrainingNormal {
            return Err(Error::Epoch);
        }
        self.phase = DisplayPhase::AwaitingMirror;
        Ok(())
    }

    /// The new mirror bridge owns a separately negotiated transport.
    pub fn activate(&mut self, epoch: u64, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        if epoch != self.epoch || self.phase != DisplayPhase::AwaitingMirror {
            return Err(Error::Epoch);
        }
        self.phase = DisplayPhase::Mirroring;
        Ok(())
    }

    pub fn refresh(&mut self, a: Authority, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        if self.normal_allowed() || a.epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = Self::expiry(a, now).and_then(|expires| {
            if self.observed.is_some_and(|old| a.observed_at < old) {
                return Err(Error::Clock);
            }
            self.observed = Some(a.observed_at);
            self.expires = Some(expires);
            Ok(())
        });
        if result.is_err() {
            self.revoke();
        }
        result
    }

    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        if self.normal_allowed() {
            return Ok(());
        }
        if self.phase == DisplayPhase::RestoreRequired {
            return Err(Error::Permission);
        }
        if self.last_now.is_some_and(|old| now < old) {
            self.revoke();
            return Err(Error::Clock);
        }
        self.last_now = Some(now);
        if self.expires.is_none_or(|expiry| now >= expiry) {
            self.revoke();
            return Err(Error::Permission);
        }
        Ok(())
    }

    pub fn revoke(&mut self) {
        if !self.normal_allowed() {
            self.phase = DisplayPhase::RestoreRequired;
        }
        self.expires = None;
    }

    /// Must follow teardown of any mirror transport AND confirmed safe
    /// display restoration (or full car-session reset). Never assume
    /// local TCP close is that acknowledgment.
    pub fn restored(&mut self, epoch: u64) -> Result<(), Error> {
        if epoch != self.epoch || self.phase != DisplayPhase::RestoreRequired {
            return Err(Error::Epoch);
        }
        self.phase = DisplayPhase::Normal;
        self.observed = None;
        self.last_now = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn a(epoch: u64, now: Instant) -> Authority {
        Authority {
            epoch,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        }
    }
    #[test]
    fn strict_transition_and_stale_ack() {
        let now = Instant::now();
        let mut o = DisplayOwnership::default();
        assert!(o.normal_allowed());
        o.reserve(a(1, now), now).unwrap();
        assert!(!o.normal_allowed());
        assert_eq!(o.activate(1, now), Err(Error::Epoch));
        assert_eq!(o.normal_drained(2, now), Err(Error::Epoch));
        o.normal_drained(1, now).unwrap();
        o.activate(1, now).unwrap();
        o.revoke();
        assert_eq!(o.phase(), DisplayPhase::RestoreRequired);
        assert_eq!(o.restored(2), Err(Error::Epoch));
        assert!(!o.normal_allowed());
        o.restored(1).unwrap();
        assert!(o.normal_allowed());
        assert_eq!(o.reserve(a(1, now), now), Err(Error::Epoch));
    }
    #[test]
    fn expiry_during_teardown_never_allows_late_activation() {
        let now = Instant::now();
        let mut o = DisplayOwnership::default();
        o.reserve(a(1, now), now).unwrap();
        assert_eq!(o.normal_drained(1, now + Duration::from_millis(250)), Err(Error::Permission));
        assert_eq!(o.phase(), DisplayPhase::RestoreRequired);
        assert!(o.activate(1, now).is_err());
        assert!(!o.normal_allowed());
    }
    #[test]
    fn refresh_requires_fresh_same_generation_and_cannot_resurrect() {
        let now = Instant::now();
        let mut o = DisplayOwnership::default();
        o.reserve(a(1, now), now).unwrap();
        o.normal_drained(1, now).unwrap();
        o.activate(1, now).unwrap();
        let later = now + Duration::from_millis(200);
        assert_eq!(o.refresh(a(2, later), later), Err(Error::Epoch));
        o.refresh(a(1, later), later).unwrap();
        assert!(o.tick(now + Duration::from_millis(300)).is_ok());
        let mut denied = a(1, now + Duration::from_millis(310));
        denied.eligibility = Eligibility::Denied;
        assert_eq!(o.refresh(denied, denied.observed_at), Err(Error::Permission));
        assert!(
            o.refresh(a(1, denied.observed_at), denied.observed_at)
                .is_err()
        );
    }
    #[test]
    fn unknown_future_or_expired_authority_cannot_reserve() {
        let now = Instant::now();
        let mut o = DisplayOwnership::default();
        let mut unknown = a(1, now);
        unknown.eligibility = Eligibility::Unknown;
        assert_eq!(o.reserve(unknown, now), Err(Error::Permission));
        assert_eq!(o.reserve(a(1, now + Duration::from_millis(1)), now), Err(Error::Permission));
        assert_eq!(o.reserve(a(1, now), now + Duration::from_millis(250)), Err(Error::Permission));
        assert!(o.normal_allowed());
    }
}
