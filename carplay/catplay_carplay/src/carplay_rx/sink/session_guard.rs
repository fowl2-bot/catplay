use log::debug;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::watch;

use crate::carplay_rx::AirPlayReceiverHandleRef;

/// Shared AirPlay server state between different server instances and between
/// different incoming (pending) connections.
#[derive(Clone)]
pub struct AirPlayServerShared {
    locked: watch::Sender<Option<AirPlayReceiverHandleRef>>,
    restricted: Arc<AtomicBool>,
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

    /// Attempt to get a session lock, or `None` if session is locked by another connection.
    ///
    /// The session will be unlocked when the returned `SessionGuard` is dropped.
    pub fn lock(&self, handle: AirPlayReceiverHandleRef) -> Option<AirPlaySessionGuard> {
        if !self.locked.send_if_modified(|x| {
            if x.is_none() {
                x.replace(handle);
                return true;
            }

            false
        }) {
            debug!("Rejecting attempt for AirPlay session lock, already locked");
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
