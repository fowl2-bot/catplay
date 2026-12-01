//! Policy for authenticated BR/EDR numeric comparison and durable admission.
//! No keys are trusted until the exact local confirmation succeeds and the
//! key is persisted. The controller loop owns this state.
use std::io;
use std::time::{Duration, Instant};

use super::bonds::{Key, Keys, MAX_KEYS};
use super::socket;
use crate::PairingRequest;

pub const WINDOW: Duration = Duration::from_secs(120);
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
type Address = [u8; 6];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingMode {
    NumericComparison,
    JustWorks,
}

impl PairingMode {
    pub fn bond_mode(self) -> super::bonds::BondMode {
        match self {
            Self::NumericComparison => super::bonds::BondMode::NumericComparison,
            Self::JustWorks => super::bonds::BondMode::JustWorks,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub address: Address,
    pub passkey: u32,
    pub just_works: bool,
}

impl Confirmation {
    pub fn parse(data: &[u8]) -> io::Result<Self> {
        if data.len() != 12 || data[..6] == [0; 6] || data[6] != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid BR/EDR confirmation"));
        }
        let confirm_hint = data[7];
        let passkey = u32::from_le_bytes(data[8..12].try_into().unwrap());
        match confirm_hint {
            0 => {
                if passkey > 999_999 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid numeric comparison"));
                }
                Ok(Self {
                    address: data[..6].try_into().unwrap(),
                    passkey,
                    just_works: false,
                })
            }
            1 => {
                // SSP Just Works uses confirm_hint=1. No numeric code is displayed;
                // the MGMT value is not a confirmation code and must not be exposed.
                Ok(Self {
                    address: data[..6].try_into().unwrap(),
                    passkey: 0,
                    just_works: true,
                })
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid confirmation hint")),
        }
    }
}

struct Pending {
    address: Address,
    deadline: Instant,
    request: PairingRequest,
    accepted: bool,
}

pub struct Policy {
    window: Option<(Instant, PairingMode)>,
    pending: Option<Pending>,
}

impl Policy {
    pub fn new() -> Self {
        Self {
            window: None,
            pending: None,
        }
    }

    pub fn open(&mut self, now: Instant, mode: PairingMode) {
        // Reopening cannot prolong an already pending confirmation. Mode changes
        // require the window to be closed and reopened explicitly.
        if self.window.is_none_or(|(deadline, current)| now >= deadline || current != mode) {
            self.cancel();
            self.window = Some((now + WINDOW, mode));
        }
    }

    pub fn is_open(&self, now: Instant) -> bool {
        self.window.is_some_and(|(deadline, _)| now < deadline)
    }

    pub fn mode(&self, now: Instant) -> Option<PairingMode> {
        self.window.and_then(|(deadline, mode)| (now < deadline).then_some(mode))
    }

    pub fn close(&mut self) {
        self.window = None;
        self.cancel();
    }

    pub fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.request.reject();
        }
    }

    pub fn begin(
        &mut self,
        confirmation: Confirmation,
        adapter: &str,
        now: Instant,
    ) -> Option<(PairingRequest, tokio::sync::oneshot::Receiver<bool>)> {
        let mode = self.mode(now)?;
        if self.pending.is_some() {
            return None;
        }
        let (kind, passkey) = match mode {
            PairingMode::NumericComparison if !confirmation.just_works => {
                (crate::PairingKind::NumericComparison, confirmation.passkey)
            }
            PairingMode::JustWorks if confirmation.just_works => (crate::PairingKind::JustWorks, 0),
            // Consent-preserving trade-off: in JW mode we advertise DisplayYesNo (not
            // NoInputNoOutput, which would let the kernel auto-accept without userspace
            // consent). A remote DisplayYesNo peer (typical iPhone) negotiates SSP Numeric
            // Comparison (confirm_hint=0), so this reject is correct; operators should use
            // the default numeric mode for such remotes. JW completion requires a
            // remote-negotiated Just Works confirmation (confirm_hint=1 observed).
            _ => return None,
        };
        let (request, response) = PairingRequest::new(
            adapter.to_owned(),
            socket::from_wire(confirmation.address).to_string(),
            None,
            passkey,
            kind,
        );
        self.pending = Some(Pending {
            address: confirmation.address,
            deadline: (now + CONFIRM_TIMEOUT).min(self.window?.0),
            request: request.clone(),
            accepted: false,
        });
        Some((request, response))
    }

    pub fn matches(&self, address: Address) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.address == address)
    }

    pub fn can_confirm(&self, request: &PairingRequest, now: Instant) -> bool {
        self.is_open(now)
            && self
                .pending
                .as_ref()
                .is_some_and(|p| p.request.same_request(request) && now < p.deadline && !p.accepted)
    }

    // Called only after a positive reply has completed successfully at MGMT.
    pub fn confirm(&mut self, request: &PairingRequest, now: Instant) -> bool {
        if !self.is_open(now) {
            return false;
        }
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        if !pending.request.same_request(request) || now >= pending.deadline || pending.accepted {
            return false;
        }
        pending.accepted = true;
        true
    }

    pub fn expire(&mut self, now: Instant) -> Option<Address> {
        if !self.is_open(now) || self.pending.as_ref().is_some_and(|p| now >= p.deadline) {
            let address = self.pending.as_ref().map(|p| p.address);
            self.cancel();
            return address;
        }
        None
    }

    // New Link Key includes the kernel's persistent-store hint. A known
    // peer's unprompted rekey is deliberately rejected in this first backend.
    pub fn candidate(&mut self, data: &[u8], keys: &Keys, now: Instant) -> io::Result<Key> {
        let reject = || io::Error::new(io::ErrorKind::PermissionDenied, "unconfirmed or nonpersistent link key");
        let mode = self.mode(now).ok_or_else(reject)?;
        if data.first() != Some(&1) {
            return Err(reject());
        }
        let key = Key::parse(&data[1..], mode.bond_mode())?;
        let pending = self.pending.as_ref().ok_or_else(reject)?;
        if !pending.accepted || now >= pending.deadline || pending.address != key.address() {
            return Err(reject());
        }
        if keys.len() >= MAX_KEYS && !keys.contains_key(&key.address()) {
            return Err(reject());
        }
        self.close();
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn numeric_confirmation(address: Address) -> Confirmation {
        Confirmation {
            address,
            passkey: 123456,
            just_works: false,
        }
    }
    fn jw_confirmation(address: Address) -> Confirmation {
        Confirmation {
            address,
            passkey: 0,
            just_works: true,
        }
    }
    fn key(address: Address, hint: u8, key_type: u8) -> Vec<u8> {
        let mut bytes = vec![0; 26];
        bytes[0] = hint;
        bytes[1..7].copy_from_slice(&address);
        bytes[8] = key_type;
        bytes[9] = 42;
        bytes
    }
    fn mgmt_confirm(address: Address, confirm_hint: u8, passkey: u32) -> Vec<u8> {
        let mut data = [0; 12];
        data[..6].copy_from_slice(&address);
        data[6] = 0;
        data[7] = confirm_hint;
        data[8..].copy_from_slice(&passkey.to_le_bytes());
        data.to_vec()
    }

    #[test]
    fn only_numeric_comparison_is_admitted_in_default_mode() {
        let mut data = [0; 12];
        data[0] = 1;
        data[8..].copy_from_slice(&123456u32.to_le_bytes());
        let parsed = Confirmation::parse(&data).unwrap();
        assert_eq!(parsed.passkey, 123456);
        assert!(!parsed.just_works);
        for (index, value) in [(6, 1), (11, 255)] {
            let mut bad = data;
            bad[index] = value;
            assert!(Confirmation::parse(&bad).is_err());
        }
        // confirm_hint=1 is Just Works, not numeric comparison
        let mut jw = data;
        jw[7] = 1;
        let parsed = Confirmation::parse(&jw).unwrap();
        assert!(parsed.just_works);
        assert_eq!(parsed.passkey, 0);
    }

    #[test]
    fn only_exact_confirmation_authorizes_one_persistent_authenticated_key() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [1; 6];
        assert!(policy.begin(numeric_confirmation(addr), "hci0", now).is_none());
        policy.open(now, PairingMode::NumericComparison);
        let (req, _response) = policy.begin(numeric_confirmation(addr), "hci0", now).unwrap();
        assert!(policy.begin(numeric_confirmation([2; 6]), "hci0", now).is_none());
        let keys = Keys::new();
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_err());
        let (other, _) = PairingRequest::new(
            "hci0".into(),
            req.remote_mac.clone(),
            None,
            req.passkey,
            crate::PairingKind::NumericComparison,
        );
        assert!(!policy.confirm(&other, now));
        assert!(policy.confirm(&req, now));
        assert!(policy.candidate(&key([2; 6], 1, 8), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 0, 8), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 7), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 4), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_ok());
        assert!(!policy.is_open(now));
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_err());
    }

    #[test]
    fn expiry_and_reopen_cannot_reuse_an_old_confirmation() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [3; 6];
        policy.open(now, PairingMode::NumericComparison);
        let (old, _response) = policy.begin(numeric_confirmation(addr), "hci0", now).unwrap();
        assert_eq!(policy.expire(now + CONFIRM_TIMEOUT), Some(addr));
        assert!(!policy.confirm(&old, now + CONFIRM_TIMEOUT));
        let (new, _response) = policy
            .begin(numeric_confirmation(addr), "hci0", now + CONFIRM_TIMEOUT)
            .unwrap();
        assert!(!policy.confirm(&old, now + CONFIRM_TIMEOUT));
        assert!(policy.confirm(&new, now + CONFIRM_TIMEOUT));
        policy.open(now + WINDOW - Duration::from_secs(1), PairingMode::NumericComparison);
        assert!(!policy.is_open(now + WINDOW));
    }

    #[test]
    fn just_works_window_requires_explicit_mode_and_accepts_confirm_hint() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [4; 6];
        policy.open(now, PairingMode::JustWorks);
        assert_eq!(policy.mode(now), Some(PairingMode::JustWorks));
        // Numeric comparison confirmation is rejected in Just Works window
        assert!(policy.begin(numeric_confirmation(addr), "hci0", now).is_none());
        let data = mgmt_confirm(addr, 1, 0);
        let confirmation = Confirmation::parse(&data).unwrap();
        assert!(confirmation.just_works);
        let (req, mut rx) = policy.begin(confirmation, "hci0", now).unwrap();
        assert!(req.is_just_works());
        assert_eq!(req.passkey, 0);
        assert!(matches!(rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
    }

    #[test]
    fn just_works_confirmation_requires_explicit_accept_and_correct_key_types() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [5; 6];
        policy.open(now, PairingMode::JustWorks);
        let (req, _response) = policy.begin(jw_confirmation(addr), "hci0", now).unwrap();
        let keys = Keys::new();
        // No key before explicit accept
        assert!(policy.candidate(&key(addr, 1, 4), &keys, now).is_err());
        assert!(policy.confirm(&req, now));
        // Authenticated numeric-comparison key types are rejected in Just Works mode
        assert!(policy.candidate(&key(addr, 1, 5), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_err());
        // Unauthenticated Just Works P-256 accepted
        assert!(policy.candidate(&key(addr, 1, 7), &keys, now).is_ok());
    }

    #[test]
    fn numeric_window_rejects_just_works_confirm_hint() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [6; 6];
        policy.open(now, PairingMode::NumericComparison);
        assert!(policy.begin(jw_confirmation(addr), "hci0", now).is_none());
    }

    #[test]
    fn closed_window_rejects_just_works() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [7; 6];
        assert!(policy.begin(jw_confirmation(addr), "hci0", now).is_none());
        policy.open(now, PairingMode::JustWorks);
        policy.close();
        assert!(policy.begin(jw_confirmation(addr), "hci0", now).is_none());
    }

    #[test]
    fn missing_just_works_confirm_event_rejects_new_link_key() {
        // Regression: on real kernels, NoInputNoOutput local IO causes the kernel
        // to auto-accept Just Works confirmation without emitting MGMT
        // UserConfirmRequest. If that missing-confirm path ever surfaces as a
        // NewLinkKey without an explicit local consent record, admission must
        // fail closed rather than persisting an unauthenticated key.
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [8; 6];
        policy.open(now, PairingMode::JustWorks);
        let keys = Keys::new();
        assert!(policy.candidate(&key(addr, 1, 7), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 4), &keys, now).is_err());
        assert!(policy.is_open(now));
    }
}
