//! Opt-in, verify-only policy for a pre-enrolled controller.
//! Enrollment and trust storage are managed separately by the owner.
//! This policy does not perform cryptography or authenticate a TCP socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Awaiting,
    Verified,
    Rejected,
}

/// One authenticated control connection, restricted to one preselected
/// controller. A mismatch permanently rejects this policy instance.
pub struct VerifyOnlyPeer {
    expected: [u8; 16],
    state: State,
}

impl VerifyOnlyPeer {
    pub fn new(expected: [u8; 16]) -> Option<Self> {
        if expected == [0; 16] {
            return None;
        }
        Some(Self {
            expected,
            state: State::Awaiting,
        })
    }
    pub fn awaiting(&self) -> bool {
        self.state == State::Awaiting
    }
    /// Invoke only on successful cryptographic PairVerify completion.
    pub(super) fn confirm(&mut self, verified: [u8; 16]) -> bool {
        let ok = self.awaiting() && self.expected == verified;
        self.state = if ok { State::Verified } else { State::Rejected };
        ok
    }
    pub fn verified(&self) -> bool {
        self.state == State::Verified
    }
    pub(super) fn reject(&mut self) {
        self.state = State::Rejected;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_nil_and_wrong_peer_permanently() {
        assert!(VerifyOnlyPeer::new([0; 16]).is_none());
        let mut p = VerifyOnlyPeer::new([1; 16]).unwrap();
        assert!(p.awaiting());
        assert!(!p.confirm([2; 16]));
        assert!(!p.awaiting());
        assert!(!p.confirm([1; 16]));
        assert!(!p.verified());
    }
    #[test]
    fn verified_is_single_transition() {
        let mut p = VerifyOnlyPeer::new([1; 16]).unwrap();
        assert!(!p.verified());
        assert!(p.confirm([1; 16]));
        assert!(p.verified());
        assert!(!p.confirm([1; 16]));
        assert!(!p.verified());
    }
    #[test]
    fn failure_cannot_retry_same_connection() {
        let mut p = VerifyOnlyPeer::new([1; 16]).unwrap();
        p.reject();
        assert!(!p.confirm([1; 16]));
    }
}
