//! Offline, deterministic startup transaction. No radio or listener is started
//! by this module; a future live adapter must await confirmed registration.
use macaddr::MacAddr6;
use std::{collections::HashSet, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Bind(MacAddr6),
    Advertise(MacAddr6),
    RegisterBluetooth,
}

/// Separate the advertised accessory ID from the shared physical adapter.
/// Never invent a virtual MAC; the caller must establish actual routing.
pub(super) fn plan(peers: &[(MacAddr6, MacAddr6)]) -> io::Result<Vec<Step>> {
    let mut peer_ids = HashSet::new();
    let mut device_ids = HashSet::new();
    if peers.is_empty() || peers.iter().any(|(peer, device)| {
        !peer_ids.insert(*peer) || !device_ids.insert(*device)
            || *device == MacAddr6::default()
    }) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            "distinct explicit AirPlay device IDs required"));
    }
    let mut order: Vec<_> = peers.iter().map(|(peer, _)| *peer).collect();
    order.sort_by_key(|peer| peer.to_string());
    let mut steps = Vec::with_capacity(order.len() * 2 + 1);
    steps.extend(order.iter().copied().map(Step::Bind));
    steps.extend(order.iter().copied().map(Step::Advertise));
    steps.push(Step::RegisterBluetooth);
    Ok(steps)
}

/// Offline execution contract; failed steps may already have side effects.
/// Undo every attempted step, including the failing one, in reverse order.
/// The backend must also invalidate all routes when startup fails. Consuming
/// the backend makes cancellation drop the entire candidate, rather than
/// leaving a partially started group available for retry.
#[cfg(test)]
async fn transaction<B: Backend>(mut backend: B, steps: Vec<Step>) -> io::Result<B> {
    let mut attempted = Vec::new();
    for step in steps {
        attempted.push(step);
        if let Err(error) = backend.apply(step).await {
            backend.invalidate_routes();
            for attempted_step in attempted.into_iter().rev() {
                backend.undo(attempted_step).await;
            }
            return Err(error);
        }
    }
    Ok(backend)
}

#[cfg(test)]
trait Backend {
    async fn apply(&mut self, step: Step) -> io::Result<()>;
    fn invalidate_routes(&mut self);
    async fn undo(&mut self, step: Step);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn mac(n: u8) -> MacAddr6 { MacAddr6::new(2,1,2,3,4,n) }

    #[derive(Debug, PartialEq, Eq)]
    enum Event { Start(Step), RevokeAll, Stop(Step) }

    struct Fake {
        log: Arc<Mutex<Vec<Event>>>,
        fail: Option<Step>,
    }

    impl Backend for Fake {
        async fn apply(&mut self, step: Step) -> io::Result<()> {
            self.log.lock().unwrap().push(Event::Start(step));
            if self.fail == Some(step) { return Err(io::Error::other("injected failure")); }
            Ok(())
        }
        fn invalidate_routes(&mut self) { self.log.lock().unwrap().push(Event::RevokeAll); }
        async fn undo(&mut self, step: Step) {
            self.log.lock().unwrap().push(Event::Stop(step));
        }
    }

    #[test]
    fn rejects_duplicate_device_ids_and_orders_endpoints_before_bluetooth() {
        assert!(plan(&[(mac(1),mac(9)), (mac(2),mac(9))]).is_err());
        assert!(plan(&[]).is_err());
        assert!(plan(&[(mac(1),mac(8)), (mac(1),mac(9))]).is_err());
        assert_eq!(plan(&[(mac(2),mac(9)), (mac(1),mac(8))]).unwrap(),
            [Step::Bind(mac(1)), Step::Bind(mac(2)), Step::Advertise(mac(1)),
             Step::Advertise(mac(2)), Step::RegisterBluetooth]);
    }

    #[tokio::test]
    async fn failure_at_each_stage_revokes_then_unwinds_in_reverse() {
        let steps = plan(&[(mac(2),mac(9)), (mac(1),mac(8))]).unwrap();
        for (i, failed) in steps.iter().copied().enumerate() {
            let log = Arc::new(Mutex::new(Vec::new()));
            let backend = Fake { log: log.clone(), fail: Some(failed) };
            assert!(transaction(backend, steps.clone()).await.is_err());
            let mut expected: Vec<_> = steps[..=i].iter().copied().map(Event::Start).collect();
            expected.push(Event::RevokeAll);
            expected.extend(steps[..=i].iter().rev().copied().map(Event::Stop));
            assert_eq!(*log.lock().unwrap(), expected);
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        assert!(transaction(Fake { log: log.clone(), fail: None }, steps.clone()).await.is_ok());
        assert_eq!(*log.lock().unwrap(), steps.into_iter().map(Event::Start).collect::<Vec<_>>());
    }
}
