use log::debug;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use tokio::sync::watch;

use crate::carplay_rx::AirPlayReceiverHandleRef;

/// One-way arbitration between the first authenticated legacy session lock
/// and startup fallback. A session that won this race permanently disarms
/// fallback for this shared receiver lifetime, even after disconnect.
#[derive(Default)]
struct StartupAdmission(AtomicU8);
impl StartupAdmission {
    const OPEN: u8 = 0;
    const SESSION_SEEN: u8 = 1;
    const SEALED: u8 = 2;

    fn claim_session(&self) -> bool {
        match self.0.compare_exchange(Self::OPEN, Self::SESSION_SEEN, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) | Err(Self::SESSION_SEEN) => true,
            Err(_) => false,
        }
    }

    fn seal_if_never_connected(&self) -> bool {
        self.0.compare_exchange(Self::OPEN, Self::SEALED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
}

/// Shared AirPlay server state between different server instances and between
/// different incoming (pending) connections.
#[derive(Clone)]
pub struct AirPlayServerShared {
    locked: watch::Sender<Option<AirPlayReceiverHandleRef>>,
    restricted: Arc<AtomicBool>,
    startup_admission: Arc<StartupAdmission>,
}

impl Default for AirPlayServerShared {
    fn default() -> Self {
        Self::new()
    }
}

impl AirPlayServerShared {
    pub fn new() -> Self {
        Self {
            locked: watch::channel(None).0,
            restricted: Arc::new(AtomicBool::new(false)),
            startup_admission: Arc::new(StartupAdmission::default()),
        }
    }

    /// A restricted listener uses the same shared state for every
    /// accepted connection. This is independent of the legacy phone
    /// lock; CarManager decides phone precedence and display safety.
    pub(super) fn lock_restricted(&self) -> Option<RestrictedSessionGuard> {
        self.restricted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(RestrictedSessionGuard(self.restricted.clone()))
    }

    /// Observes session lock state.
    pub fn subscribe(&self) -> watch::Receiver<Option<AirPlayReceiverHandleRef>> {
        self.locked.subscribe()
    }

    pub fn borrow(&self) -> Option<AirPlayReceiverHandleRef> {
        self.locked.borrow().clone()
    }

    /// Atomically seal legacy session admission for startup fallback only if
    /// no session lock has ever been acquired. If a session wins concurrently,
    /// sealing fails and the caller must leave that receiver running. A
    /// sealed instance must never be reused to accept a subsequent phone.
    pub fn seal_startup_fallback(&self) -> bool {
        self.startup_admission.seal_if_never_connected()
    }

    /// Attempt to get a session lock, or `None` if session is locked by another connection.
    ///
    /// The session will be unlocked when the returned `SessionGuard` is dropped.
    pub fn lock(&self, handle: AirPlayReceiverHandleRef) -> Option<AirPlaySessionGuard> {
        if !self.locked.send_if_modified(|x| {
            if x.is_none() && self.startup_admission.claim_session() {
                x.replace(handle);
                return true;
            }

            false
        }) {
            debug!("Rejecting attempt for AirPlay session lock, locked or admission sealed");
            return None;
        }

        debug!("Locking AirPlay session");
        Some(AirPlaySessionGuard {
            locked: self.locked.clone(),
        })
    }
}

pub struct AirPlaySessionGuard {
    locked: watch::Sender<Option<AirPlayReceiverHandleRef>>,
}

impl Drop for AirPlaySessionGuard {
    fn drop(&mut self) {
        debug!("Unlocking AirPlay session!");
        self.locked.send_replace(None);
    }
}

/// Keep the slot occupied while any verified media capability exists,
/// even after control revocation. Drop cannot unlock a later owner.
pub(super) struct RestrictedSessionGuard(Arc<AtomicBool>);
impl Drop for RestrictedSessionGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_seal_and_session_claim_are_mutually_exclusive() {
        let admission=StartupAdmission::default();
        assert!(admission.claim_session());
        assert!(admission.claim_session());
        assert!(!admission.seal_if_never_connected());
        let admission=StartupAdmission::default();
        assert!(admission.seal_if_never_connected());
        assert!(!admission.claim_session());
        assert!(!admission.seal_if_never_connected());
    }

    #[test]
    fn startup_arbitration_is_shared_across_clones_not_instances() {
        let a=AirPlayServerShared::new();
        let alias=a.clone();
        let b=AirPlayServerShared::new();
        assert!(a.seal_startup_fallback());
        assert!(!alias.startup_admission.claim_session());
        assert!(b.startup_admission.claim_session());
        assert!(!b.seal_startup_fallback());
    }

    #[test]
    fn racing_claim_and_seal_have_exactly_one_winner() {
        for _ in 0..32 {
            let admission=Arc::new(StartupAdmission::default());
            let barrier=Arc::new(std::sync::Barrier::new(2));
            let other=admission.clone();
            let start=barrier.clone();
            let claim=std::thread::spawn(move || {
                start.wait();
                other.claim_session()
            });
            barrier.wait();
            let sealed=admission.seal_if_never_connected();
            assert_ne!(sealed,claim.join().unwrap());
        }
    }

    #[test]
    fn restricted_reservations_are_instance_scoped() {
        let a = AirPlayServerShared::new();
        let a_alias = a.clone();
        let b = AirPlayServerShared::new();
        let first = a.lock_restricted().expect("first receiver");
        let second = b.lock_restricted().expect("independent receiver");
        assert!(a_alias.lock_restricted().is_none());
        assert!(b.lock_restricted().is_none());
        drop(first);
        let replacement = a.lock_restricted().expect("first receiver released");
        assert!(b.lock_restricted().is_none());
        drop(second);
        assert!(b.lock_restricted().is_some());
        assert!(a_alias.lock_restricted().is_none());
        drop(replacement);
    }
}
