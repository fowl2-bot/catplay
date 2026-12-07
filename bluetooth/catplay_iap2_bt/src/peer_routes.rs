//! Immutable, explicit routing table. An absent peer never falls back.
use std::collections::HashMap;
use std::io;
use macaddr::MacAddr6;

#[derive(Clone)]
pub(crate) struct PeerRoutes<T>(HashMap<MacAddr6, T>);

impl<T> PeerRoutes<T> {
    pub(crate) fn new(entries: impl IntoIterator<Item = (MacAddr6, T)>) -> io::Result<Self> {
        let mut routes = HashMap::new();
        for (peer, route) in entries {
            if routes.insert(peer, route).is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "duplicate Bluetooth peer route"));
            }
        }
        if routes.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty Bluetooth peer routes"));
        }
        Ok(Self(routes))
    }

    pub(crate) fn get(&self, peer: MacAddr6) -> Option<&T> {
        self.0.get(&peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_only_exact_peer_and_rejects_duplicate_or_empty_config() {
        let a = MacAddr6::new(2, 1, 2, 3, 4, 5);
        let b = MacAddr6::new(2, 1, 2, 3, 4, 6);
        let unknown = MacAddr6::new(2, 1, 2, 3, 4, 7);
        let routes = PeerRoutes::new([(a, "receiver-a"), (b, "receiver-b")]).unwrap();
        assert_eq!(routes.get(a), Some(&"receiver-a"));
        assert_eq!(routes.get(b), Some(&"receiver-b"));
        assert_eq!(routes.get(unknown), None);
        assert!(PeerRoutes::new([(a, "receiver-a"), (a, "receiver-b")]).is_err());
        assert!(PeerRoutes::<&str>::new([]).is_err());
    }

    #[tokio::test]
    async fn revoking_one_route_does_not_stop_the_other() {
        use tokio::sync::{oneshot, watch};
        use crate::while_registration_live;
        let (a, a_live) = watch::channel(true);
        let (b, b_live) = watch::channel(true);
        let (registration, registered) = watch::channel(true);
        let (a_started, a_started_rx) = oneshot::channel();
        let (b_started, b_started_rx) = oneshot::channel();
        let start = |route, registered, started: oneshot::Sender<()>| tokio::spawn(async move {
            while_registration_live(registered, while_registration_live(route, async move {
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            })).await;
        });
        let ta = start(a_live, registered.clone(), a_started);
        let tb = start(b_live, registered, b_started);
        a_started_rx.await.unwrap();
        b_started_rx.await.unwrap();
        a.send_replace(false);
        tokio::time::timeout(std::time::Duration::from_secs(1), ta).await.unwrap().unwrap();
        assert!(!tb.is_finished());
        assert!(*b.borrow());
        registration.send_replace(false);
        tokio::time::timeout(std::time::Duration::from_secs(1), tb).await.unwrap().unwrap();
    }

}
