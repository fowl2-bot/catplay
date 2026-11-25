//! Trusted local evidence feed. Never coalesce away a denial or a
//! discontinuity. No clock or heartbeat can turn unknown into eligible.
use super::{Authority, Eligibility, Error};
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

struct State {
    latest: Authority,
    revoked: bool,
    owner: Option<Weak<()>>,
}

/// Single writer, tied to the evidence provider's lifetime.
pub struct AuthorityPublisher(Arc<Mutex<State>>);
#[derive(Clone)]
pub struct AuthorityReader(Arc<Mutex<State>>);

impl AuthorityPublisher {
    pub fn new(initial: Authority, now: Instant) -> Result<(Self, AuthorityReader), Error> {
        if !fresh(initial, now) {
            return Err(Error::Permission);
        }
        let state = Arc::new(Mutex::new(State {
            latest: initial,
            revoked: false,
            owner: None,
        }));
        Ok((Self(state.clone()), AuthorityReader(state)))
    }

    /// Publish the actual observation timestamp. Do not re-stamp a
    /// cached observation. Any invalid/discontinuous observation is
    /// terminal until a new generation is constructed.
    pub fn publish(&mut self, authority: Authority, now: Instant) -> Result<(), Error> {
        let mut state = self.0.lock().map_err(|_| Error::Permission)?;
        if state.revoked
            || !owner_live(&state)
            || authority.epoch != state.latest.epoch
            || authority.observed_at < state.latest.observed_at
            || !fresh(state.latest, now)
            || !fresh(authority, now)
        {
            state.revoked = true;
            return Err(Error::Permission);
        }
        state.latest = authority;
        Ok(())
    }
    pub fn revoke(&mut self) {
        if let Ok(mut state) = self.0.lock() {
            state.revoked = true;
        }
    }
}
impl Drop for AuthorityPublisher {
    fn drop(&mut self) {
        self.revoke();
    }
}
impl AuthorityReader {
    /// Equality of generation capabilities, not merely numerical epochs.
    pub fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Bind one generation to one local owner-port lifetime. A failed
    /// enqueue may be retried on the same port, never rebound to another
    /// port or resurrected after the original owner has disappeared.
    #[allow(dead_code)] // Standalone media-core harness excludes the owner port.
    pub(crate) fn bind_owner(&self, owner: &Arc<()>) -> Result<(), Error> {
        let mut state = self.0.lock().map_err(|_| Error::Permission)?;
        if state.revoked || !owner_live(&state) {
            state.revoked = true;
            return Err(Error::Permission);
        }
        let candidate = Arc::downgrade(owner);
        if let Some(existing) = state.owner.as_ref() {
            if !existing.ptr_eq(&candidate) {
                return Err(Error::Permission);
            }
        } else {
            state.owner = Some(candidate);
        }
        Ok(())
    }

    /// Check freshness at the actual use site, including each write.
    /// A stale read latches terminal, even if the writer resumes.
    pub fn current(&self, now: Instant) -> Result<Authority, Error> {
        let mut state = self.0.lock().map_err(|_| Error::Permission)?;
        if state.revoked || !owner_live(&state) || !fresh(state.latest, now) {
            state.revoked = true;
            return Err(Error::Permission);
        }
        Ok(state.latest)
    }
}
fn owner_live(state: &State) -> bool {
    state
        .owner
        .as_ref()
        .is_none_or(|owner| owner.strong_count() != 0)
}
fn fresh(a: Authority, now: Instant) -> bool {
    a.epoch != 0
        && a.eligibility == Eligibility::Eligible
        && a.observed_at <= now
        && now.saturating_duration_since(a.observed_at) < Duration::from_millis(250)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn eligible(now: Instant) -> Authority {
        Authority {
            epoch: 5,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        }
    }
    #[test]
    fn owner_drop_invalidates_all_readers_and_publisher() {
        let now = Instant::now();
        let (mut publisher, reader) = AuthorityPublisher::new(eligible(now), now).unwrap();
        let owner = Arc::new(());
        let other = Arc::new(());
        let clone = reader.clone();
        reader.bind_owner(&owner).unwrap();
        clone.bind_owner(&owner).unwrap();
        assert_eq!(reader.bind_owner(&other), Err(Error::Permission));
        assert!(reader.current(now).is_ok());
        drop(owner);
        assert!(matches!(clone.current(now), Err(Error::Permission)));
        assert_eq!(publisher.publish(eligible(now), now), Err(Error::Permission));
        assert_eq!(reader.bind_owner(&other), Err(Error::Permission));
    }
    #[test]
    fn owner_drop_denies_publisher_even_without_intervening_read() {
        let now = Instant::now();
        let (mut publisher, reader) = AuthorityPublisher::new(eligible(now), now).unwrap();
        let owner = Arc::new(());
        reader.bind_owner(&owner).unwrap();
        drop(owner);
        assert_eq!(publisher.publish(eligible(now), now), Err(Error::Permission));
        assert!(matches!(reader.current(now), Err(Error::Permission)));
    }
    #[test]
    fn deny_cannot_be_overwritten_between_reads() {
        let now = Instant::now();
        let (mut tx, rx) = AuthorityPublisher::new(eligible(now), now).unwrap();
        let mut denied = eligible(now);
        denied.eligibility = Eligibility::Denied;
        assert_eq!(tx.publish(denied, now), Err(Error::Permission));
        assert_eq!(tx.publish(eligible(now), now), Err(Error::Permission));
        assert!(rx.current(now).is_err());
    }
    #[test]
    fn stale_provider_cannot_resume_generation() {
        let now = Instant::now();
        let (mut tx, rx) = AuthorityPublisher::new(eligible(now), now).unwrap();
        let later = now + Duration::from_millis(250);
        assert!(tx.publish(eligible(later), later).is_err());
        assert!(rx.current(later).is_err());
    }
    #[test]
    fn actual_refresh_and_provider_drop() {
        let now = Instant::now();
        let (mut tx, rx) = AuthorityPublisher::new(eligible(now), now).unwrap();
        let later = now + Duration::from_millis(200);
        tx.publish(eligible(later), later).unwrap();
        assert_eq!(
            rx.current(now + Duration::from_millis(400))
                .unwrap()
                .observed_at,
            later
        );
        drop(tx);
        assert!(rx.current(later).is_err());
    }
    #[test]
    fn unknown_epoch_and_future_are_rejected() {
        let now = Instant::now();
        let mut a = eligible(now);
        a.eligibility = Eligibility::Unknown;
        assert!(AuthorityPublisher::new(a, now).is_err());
        assert!(AuthorityPublisher::new(eligible(now + Duration::from_millis(1)), now).is_err());
        let (mut tx, rx) = AuthorityPublisher::new(eligible(now), now).unwrap();
        let mut foreign = eligible(now);
        foreign.epoch = 6;
        assert!(tx.publish(foreign, now).is_err());
        assert!(rx.current(now).is_err());
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    #[test]
    fn same_epoch_does_not_mean_same_capability() {
        let now = Instant::now();
        let a = Authority {
            epoch: 8,
            observed_at: now,
            eligibility: Eligibility::Eligible,
        };
        let (_p, x) = AuthorityPublisher::new(a, now).unwrap();
        let (_q, y) = AuthorityPublisher::new(a, now).unwrap();
        assert!(x.same_generation(&x.clone()));
        assert!(!x.same_generation(&y));
    }
}
