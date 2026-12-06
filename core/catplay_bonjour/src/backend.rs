use std::{
    io,
    str::FromStr,
    sync::{Arc, atomic::{AtomicU8, Ordering}},
};

use tokio::sync::broadcast;

use crate::BonjourMeta;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendEvent {
    Resolved(BonjourMeta),
    Removed { service_type: String, fullname: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RegistrationStatus {
    Pending = 0,
    Active = 1,
    Failed = 2,
    Closed = 3,
}

impl RegistrationStatus {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Pending,
            1 => Self::Active,
            2 => Self::Failed,
            3 => Self::Closed,
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReannounceOutcome {
    Reannounced,
    Unsupported,
    NotActive,
}

pub(crate) type RegistrationToken = Arc<AtomicU8>;

pub(crate) fn status_of(token: &AtomicU8) -> RegistrationStatus {
    RegistrationStatus::from_u8(token.load(Ordering::Acquire))
}

pub(crate) fn is_terminal(token: &AtomicU8) -> bool {
    matches!(status_of(token), RegistrationStatus::Failed | RegistrationStatus::Closed)
}

pub(crate) fn mark_status(token: &AtomicU8, status: RegistrationStatus) {
    token.store(status as u8, Ordering::Release);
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

impl BackendSelector {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MdnsSd => "mdns-sd",
            Self::Native => "native",
            Self::Raw => "raw",
        }
    }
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
    pub fn new(meta: BonjourMeta, token: RegistrationToken) -> Self {
        let auto_ips = meta.ips.is_empty();
        Self { meta, token, auto_ips }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
