use std::sync::{Arc, Mutex};

use log::info;

use crate::{
    BonjourMeta, ReannounceOutcome, RegistrationStatus,
    backend::{RegistrationToken, status_of},
};

#[derive(Clone)]
pub struct BonjourEntryHandle {
    meta: Arc<BonjourMeta>,
    status: RegistrationToken,
    reannounce_fn: Arc<dyn Fn() -> ReannounceOutcome + Send + Sync>,
    close_fn: Arc<dyn Fn() + Send + Sync>,
    closed: Arc<Mutex<bool>>,
}

impl BonjourEntryHandle {
    pub(crate) fn new(
        meta: BonjourMeta,
        status: RegistrationToken,
        reannounce_fn: Arc<dyn Fn() -> ReannounceOutcome + Send + Sync>,
        close_fn: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            meta: Arc::new(meta),
            status,
            reannounce_fn,
            close_fn,
            closed: Arc::new(Mutex::new(false)),
        }
    }

    /// Returns current backend registration health. `Failed` means the
    /// backend reported an async registration failure (e.g. DNS-SD callback
    /// error after a pending start); callers should drop and re-register.
    pub fn registration_status(&self) -> RegistrationStatus {
        status_of(&self.status)
    }

    /// Observe the current registration and subsequent backend transitions.
    /// Hold no watch borrow across an await. Pending is not ready.
    pub fn subscribe_registration(&self) -> tokio::sync::watch::Receiver<RegistrationStatus> {
        self.status.subscribe()
    }

    pub fn is_healthy(&self) -> bool {
        matches!(self.registration_status(), RegistrationStatus::Pending | RegistrationStatus::Active)
    }

    /// Force reannouncment but without unregistering. Returns whether the
    /// backend actually performed a reannouncement or only validated state.
    pub fn reannounce(&self) -> ReannounceOutcome {
        if *self.closed.lock().unwrap() {
            return ReannounceOutcome::NotActive;
        }
        (self.reannounce_fn)()
    }

    /// Prevent further calls to [reannounce] from doing anything and unregister the service.
    pub fn close(&self) {
        let mut closed = self.closed.lock().unwrap();
        if !*closed {
            info!(
                "Stopping advertisement of Bonjour '{}' at {}",
                self.meta.instance_name, self.meta.service_type
            );

            (self.close_fn)();
            *closed = true;
        }
    }
}

impl Drop for BonjourEntryHandle {
    fn drop(&mut self) {
        // Auto-close only when the very last handle clone is dropped.
        // Dropping transient clones (e.g. inviter-owned) must not disable reannounce
        // on the primary owner.
        if Arc::strong_count(&self.meta) == 1 {
            self.close();
        }
    }
}
