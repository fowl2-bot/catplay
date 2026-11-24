//! Reverse media socket binding to the exact local/remote addresses of
//! an authenticated control connection. This is an additional routing
//! restriction, NOT authentication; same-address attackers still require
//! media cryptographic authentication.
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaPeerBinding {
    local: SocketAddr,
    peer: SocketAddr,
}

impl MediaPeerBinding {
    pub fn new(local: SocketAddr, peer: SocketAddr) -> Option<Self> {
        fn concrete(a: SocketAddr) -> bool {
            let ip = a.ip();
            !ip.is_unspecified() && !ip.is_multicast() && ip != IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
        }
        if !concrete(local) || !concrete(peer) || local.is_ipv4() != peer.is_ipv4() {
            return None;
        }
        Some(Self { local, peer })
    }

    /// Compare interface-specific IP endpoints, not the ephemeral TCP
    /// ports. Reject v4/v6 representation changes instead of silently
    /// broadening the allowed address.
    pub fn matches(&self, local: SocketAddr, peer: SocketAddr) -> bool {
        fn endpoint(a: SocketAddr, b: SocketAddr) -> bool {
            match (a, b) {
                (SocketAddr::V4(a), SocketAddr::V4(b)) => a.ip() == b.ip(),
                (SocketAddr::V6(a), SocketAddr::V6(b)) => a.ip() == b.ip() && a.scope_id() == b.scope_id(),
                _ => false,
            }
        }
        endpoint(self.local, local) && endpoint(self.peer, peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn reverse_ports_may_differ_but_endpoints_must_match() {
        let b = MediaPeerBinding::new(addr("192.168.1.2:7000"), addr("192.168.1.3:43100")).unwrap();
        assert!(b.matches(addr("192.168.1.2:50123"), addr("192.168.1.3:50200")));
        assert!(!b.matches(addr("192.168.1.4:50123"), addr("192.168.1.3:50200")));
        assert!(!b.matches(addr("192.168.1.2:50123"), addr("192.168.1.5:50200")));
    }
    #[test]
    fn v6_scope_is_part_of_binding() {
        let b = MediaPeerBinding::new(addr("[fe80::1%4]:7000"), addr("[fe80::2%4]:43000")).unwrap();
        assert!(b.matches(addr("[fe80::1%4]:5000"), addr("[fe80::2%4]:5001")));
        assert!(!b.matches(addr("[fe80::1%4]:5000"), addr("[fe80::2%5]:5001")));
    }
    #[test]
    fn wildcard_broadcast_and_mixed_family_rejected() {
        for p in [
            "0.0.0.0:5000",
            "255.255.255.255:5000",
            "224.0.0.1:5000",
            "[::ffff:192.168.1.2]:5000",
        ] {
            assert!(MediaPeerBinding::new(addr("192.168.1.2:7000"), addr(p)).is_none());
        }
    }
}
