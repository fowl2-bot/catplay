use std::{io, str::FromStr, sync::Arc};

use tokio::sync::{broadcast, watch};

use crate::BonjourMeta;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendEvent {
    Resolved(BonjourMeta),
    Removed { service_type: String, fullname: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistrationStatus {
    Pending,
    Active,
    Failed,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReannounceOutcome {
    Reannounced,
    Unsupported,
    NotActive,
}

pub(crate) type RegistrationToken = Arc<watch::Sender<RegistrationStatus>>;

pub(crate) fn registration_token(status: RegistrationStatus) -> RegistrationToken {
    Arc::new(watch::channel(status).0)
}

pub(crate) fn status_of(token: &RegistrationToken) -> RegistrationStatus {
    *token.borrow()
}

pub(crate) fn is_terminal(token: &RegistrationToken) -> bool {
    matches!(status_of(token), RegistrationStatus::Failed | RegistrationStatus::Closed)
}

pub(crate) fn mark_status(token: &RegistrationToken, status: RegistrationStatus) {
    token.send_if_modified(|current| {
        if *current == status
            || matches!(*current, RegistrationStatus::Closed)
            || (*current == RegistrationStatus::Failed && status != RegistrationStatus::Closed)
        {
            return false;
        }
        *current = status;
        true
    });
}

/// A delayed success callback cannot revive a failed or closed registration.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn mark_active(token: &RegistrationToken) {
    token.send_if_modified(|current| {
        if *current != RegistrationStatus::Pending {
            return false;
        }
        *current = RegistrationStatus::Active;
        true
    });
}

pub(crate) trait MdnsBackend: Send + Sync {
    fn register(&self, meta: &BonjourMeta) -> io::Result<RegistrationToken>;
    fn unregister(&self, meta: &BonjourMeta, token: &RegistrationToken);
    fn reannounce(&self, fullname: &str, token: &RegistrationToken) -> ReannounceOutcome;
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent>;
    fn snapshot_service(&self, service_type: &str) -> Vec<BonjourMeta>;
    fn query_service(&self, service_type: &str);
}

/// Runtime transport selection. The portable default is deliberately explicit;
/// legacy Linux callers can retain the raw SO_BINDTODEVICE/netlink transport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackendSelector {
    #[default]
    MdnsSd,
    Native,
    Raw,
}

impl FromStr for BackendSelector {
    type Err = io::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "mdns-sd" => Ok(Self::MdnsSd),
            "native" => Ok(Self::Native),
            "raw" => Ok(Self::Raw),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "expected one of: mdns-sd, native, raw")),
        }
    }
}

/// Preserve the existing with_iface defaults; only explicit overrides change
/// the backend. A malformed environment value must not silently fall back.
fn select_for_iface(value: Option<&str>) -> io::Result<BackendSelector> {
    match value {
        Some(value) => value.parse(),
        None => {
            #[cfg(target_os = "linux")]
            let default = BackendSelector::Raw;
            #[cfg(not(target_os = "linux"))]
            let default = BackendSelector::default();
            Ok(default)
        }
    }
}

pub fn configured_iface_backend() -> io::Result<BackendSelector> {
    match std::env::var("CATPLAY_BONJOUR_BACKEND") {
        Ok(value) => select_for_iface(Some(&value)),
        Err(std::env::VarError::NotPresent) => select_for_iface(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CATPLAY_BONJOUR_BACKEND must be valid UTF-8",
        )),
    }
}

#[cfg(feature = "mdns-sd")]
pub(crate) struct TrackedRegistration {
    pub meta: BonjourMeta,
    pub token: RegistrationToken,
    pub auto_ips: bool,
}

#[cfg(feature = "mdns-sd")]
impl TrackedRegistration {
    pub fn new(meta: BonjourMeta, token: RegistrationToken, auto_ips: bool) -> Self {
        Self { meta, token, auto_ips }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registration_notifies_without_polling_and_stays_terminal() {
        let token = registration_token(RegistrationStatus::Pending);
        let mut observer = token.subscribe();
        assert_eq!(*observer.borrow_and_update(), RegistrationStatus::Pending);
        assert!(!observer.has_changed().unwrap());
        mark_status(&token, RegistrationStatus::Active);
        observer.changed().await.unwrap();
        assert_eq!(*observer.borrow_and_update(), RegistrationStatus::Active);
        mark_status(&token, RegistrationStatus::Pending);
        observer.changed().await.unwrap();
        assert_eq!(*observer.borrow_and_update(), RegistrationStatus::Pending);
        mark_status(&token, RegistrationStatus::Failed);
        mark_status(&token, RegistrationStatus::Active);
        observer.changed().await.unwrap();
        assert_eq!(*observer.borrow_and_update(), RegistrationStatus::Failed);
        mark_status(&token, RegistrationStatus::Closed);
        observer.changed().await.unwrap();
        mark_status(&token, RegistrationStatus::Pending);
        assert_eq!(*observer.borrow_and_update(), RegistrationStatus::Closed);
        assert!(!observer.has_changed().unwrap());
    }

    #[test]
    fn mark_active_only_promotes_a_pending_registration() {
        let token = registration_token(RegistrationStatus::Pending);
        mark_active(&token);
        assert_eq!(status_of(&token), RegistrationStatus::Active);
        mark_status(&token, RegistrationStatus::Failed);
        mark_active(&token);
        assert_eq!(status_of(&token), RegistrationStatus::Failed);
        let closed = registration_token(RegistrationStatus::Closed);
        mark_active(&closed);
        assert_eq!(status_of(&closed), RegistrationStatus::Closed);
    }

    #[test]
    fn iface_selection_preserves_legacy_defaults_and_accepts_explicit_override() {
        #[cfg(target_os = "linux")]
        assert_eq!(select_for_iface(None).unwrap(), BackendSelector::Raw);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(select_for_iface(None).unwrap(), BackendSelector::MdnsSd);
        for (value, expected) in [
            ("raw", BackendSelector::Raw),
            ("mdns-sd", BackendSelector::MdnsSd),
            ("native", BackendSelector::Native),
        ] {
            assert_eq!(select_for_iface(Some(value)).unwrap(), expected);
        }
        for value in ["", "auto", "RAW", " mdns-sd"] {
            assert_eq!(select_for_iface(Some(value)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn selector_defaults_to_mdns_sd_and_rejects_unknown_values() {
        assert_eq!(BackendSelector::default(), BackendSelector::MdnsSd);
        assert_eq!("mdns-sd".parse::<BackendSelector>().unwrap(), BackendSelector::MdnsSd);
        assert_eq!("native".parse::<BackendSelector>().unwrap(), BackendSelector::Native);
        assert_eq!("raw".parse::<BackendSelector>().unwrap(), BackendSelector::Raw);
        assert_eq!("auto".parse::<BackendSelector>().unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
