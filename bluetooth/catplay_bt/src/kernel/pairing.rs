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

#[derive(Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub address: Address,
    pub passkey: u32,
}

impl Confirmation {
    pub fn parse(data: &[u8]) -> io::Result<Self> {
        if data.len() != 12 || data[..6] == [0; 6] || data[6] != 0 || data[7] != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not BR/EDR numeric comparison"));
        }
        let passkey = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if passkey > 999_999 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid numeric comparison"));
        }
        Ok(Self {
            address: data[..6].try_into().unwrap(),
            passkey,
        })
    }
}

struct Pending {
    address: Address,
    deadline: Instant,
    request: PairingRequest,
    accepted: bool,
}

pub struct Policy {
    window: Option<Instant>,
    pending: Option<Pending>,
}

impl Policy {
    pub fn new() -> Self {
        Self {
            window: None,
            pending: None,
        }
    }

    pub fn open(&mut self, now: Instant) {
        // Reopening cannot prolong an already pending confirmation.
        if self.window.is_none_or(|deadline| now >= deadline) {
            self.cancel();
            self.window = Some(now + WINDOW);
        }
    }

    pub fn is_open(&self, now: Instant) -> bool {
        self.window.is_some_and(|deadline| now < deadline)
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
        if !self.is_open(now) || self.pending.is_some() {
            return None;
        }
        let (request, response) = PairingRequest::new(
            adapter.to_owned(),
            socket::from_wire(confirmation.address).to_string(),
            None,
            confirmation.passkey,
        );
        self.pending = Some(Pending {
            address: confirmation.address,
            deadline: (now + CONFIRM_TIMEOUT).min(self.window.unwrap()),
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
        if data.first() != Some(&1) || !self.is_open(now) {
            return Err(reject());
        }
        let key = Key::parse(&data[1..])?;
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
    fn confirmation(address: Address) -> Confirmation {
        Confirmation { address, passkey: 123456 }
    }
    fn key(address: Address, hint: u8, key_type: u8) -> Vec<u8> {
        let mut bytes = vec![0; 26];
        bytes[0] = hint;
        bytes[1..7].copy_from_slice(&address);
        bytes[8] = key_type;
        bytes[9] = 42;
        bytes
    }

    #[test]
    fn only_numeric_comparison_is_admitted() {
        let mut data = [0; 12];
        data[0] = 1;
        data[8..].copy_from_slice(&123456u32.to_le_bytes());
        assert_eq!(Confirmation::parse(&data).unwrap().passkey, 123456);
        for (index, value) in [(6, 1), (7, 1), (11, 255)] {
            let mut bad = data;
            bad[index] = value;
            assert!(Confirmation::parse(&bad).is_err());
        }
    }

    #[test]
    fn only_exact_confirmation_authorizes_one_persistent_authenticated_key() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [1; 6];
        assert!(policy.begin(confirmation(addr), "hci0", now).is_none());
        policy.open(now);
        let (req, _response) = policy.begin(confirmation(addr), "hci0", now).unwrap();
        assert!(policy.begin(confirmation([2; 6]), "hci0", now).is_none());
        let keys = Keys::new();
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_err());
        let (other, _) = PairingRequest::new("hci0".into(), req.remote_mac.clone(), None, req.passkey);
        assert!(!policy.confirm(&other, now));
        assert!(policy.confirm(&req, now));
        assert!(policy.candidate(&key([2; 6], 1, 8), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 0, 8), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 7), &keys, now).is_err());
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_ok());
        assert!(!policy.is_open(now));
        assert!(policy.candidate(&key(addr, 1, 8), &keys, now).is_err());
    }

    #[test]
    fn expiry_and_reopen_cannot_reuse_an_old_confirmation() {
        let mut policy = Policy::new();
        let now = Instant::now();
        let addr = [3; 6];
        policy.open(now);
        let (old, _response) = policy.begin(confirmation(addr), "hci0", now).unwrap();
        assert_eq!(policy.expire(now + CONFIRM_TIMEOUT), Some(addr));
        assert!(!policy.confirm(&old, now + CONFIRM_TIMEOUT));
        let (new, _response) = policy
            .begin(confirmation(addr), "hci0", now + CONFIRM_TIMEOUT)
            .unwrap();
        assert!(!policy.confirm(&old, now + CONFIRM_TIMEOUT));
        assert!(policy.confirm(&new, now + CONFIRM_TIMEOUT));
        policy.open(now + WINDOW - Duration::from_secs(1));
        assert!(!policy.is_open(now + WINDOW));
    }
}
