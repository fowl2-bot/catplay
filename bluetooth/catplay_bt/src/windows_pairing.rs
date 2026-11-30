//! Windows SSP pairing policy.
//!
//! Windows owns radio discovery/association and may present desktop consent UI.
//! This module makes the app-level decision explicit: only ConfirmOnly /
//! Just Works ceremonies that were explicitly requested are accepted. Numeric
//! comparison, PIN/display, and unexpected ceremonies are cancelled. No PINs,
//! passkeys, or confirmation values are logged.
use log::{info, warn};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingKind {
    ConfirmOnly,
    DisplayPin,
    ProvidePin,
    ConfirmPinMatch,
    ProvidePasswordCredential,
    Unknown(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingDecision {
    Accept,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PairingPolicy {
    pub allow_confirm_only: bool,
}

impl PairingPolicy {
    pub const fn just_works() -> Self {
        Self { allow_confirm_only: true }
    }

    pub fn decide(self, kind: PairingKind) -> PairingDecision {
        match kind {
            PairingKind::ConfirmOnly if self.allow_confirm_only => {
                info!("Windows Bluetooth pairing: accepting ConfirmOnly/Just Works ceremony after explicit local request");
                PairingDecision::Accept
            }
            PairingKind::ConfirmOnly => {
                warn!("Windows Bluetooth pairing: cancelling ConfirmOnly ceremony because no explicit local request is active");
                PairingDecision::Cancel
            }
            PairingKind::ConfirmPinMatch => {
                warn!("Windows Bluetooth pairing: cancelling numeric-comparison ceremony; app cannot silently verify OS-controlled value");
                PairingDecision::Cancel
            }
            PairingKind::DisplayPin | PairingKind::ProvidePin | PairingKind::ProvidePasswordCredential => {
                warn!("Windows Bluetooth pairing: cancelling PIN/password ceremony; unsupported for iAP2 Just Works flow");
                PairingDecision::Cancel
            }
            PairingKind::Unknown(value) => {
                warn!("Windows Bluetooth pairing: cancelling unknown ceremony kind {value}");
                PairingDecision::Cancel
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn just_works_accepts_only_confirm_only() {
        let policy = PairingPolicy::just_works();
        assert_eq!(policy.decide(PairingKind::ConfirmOnly), PairingDecision::Accept);
        for kind in [
            PairingKind::DisplayPin,
            PairingKind::ProvidePin,
            PairingKind::ConfirmPinMatch,
            PairingKind::ProvidePasswordCredential,
            PairingKind::Unknown(99),
        ] {
            assert_eq!(policy.decide(kind), PairingDecision::Cancel);
        }
    }

    #[test]
    fn confirm_only_is_not_accepted_without_explicit_request() {
        let policy = PairingPolicy { allow_confirm_only: false };
        assert_eq!(policy.decide(PairingKind::ConfirmOnly), PairingDecision::Cancel);
    }
}
