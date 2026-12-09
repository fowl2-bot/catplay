//! Offline, deterministic startup transaction. No radio or listener is started
//! by this module; a future live adapter must await confirmed registration.
use macaddr::MacAddr6;
use std::{collections::HashSet, io, time::Duration};
use catplay_bonjour::RegistrationStatus;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Bind(MacAddr6),
    Advertise(MacAddr6),
    RegisterBluetooth,
}

/// Explicit startup plan. Commit applies steps in order; rollback revokes
/// routes and undoes every attempted step in reverse, including failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivationPlan {
    steps: Vec<Step>,
}

impl ActivationPlan {
    pub fn steps(&self) -> &[Step] { &self.steps }
}

/// Separate the advertised accessory ID from the shared physical adapter.
/// Never invent a virtual MAC; the caller must establish actual routing.
pub(crate) fn plan(peers: &[(MacAddr6, MacAddr6)]) -> io::Result<ActivationPlan> {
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
    Ok(ActivationPlan { steps })
}

/// Await the current health of the entire advertisement set. A single
/// timeout bounds startup, not a polling interval. All receivers are
/// inspected after each event so a failed earlier registration cannot be
/// hidden by a later pending one. Active means backend-reported readiness,
/// not evidence that a phone discovered or accepted the service.
pub(super) async fn await_advertisements(
    registrations: &mut [watch::Receiver<RegistrationStatus>],
    timeout: Duration,
) -> io::Result<()> {
    if registrations.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no advertisement registrations"));
    }
    tokio::time::timeout(timeout, async {
        loop {
            let mut ready = true;
            for registration in registrations.iter_mut() {
                if registration.has_changed().is_err() {
                    return Err(io::Error::other("advertisement owner dropped"));
                }
                match *registration.borrow_and_update() {
                    RegistrationStatus::Active => {}
                    RegistrationStatus::Pending => ready = false,
                    RegistrationStatus::Failed | RegistrationStatus::Closed =>
                        return Err(io::Error::other("advertisement registration failed or closed")),
                }
            }
            if ready { return Ok(()); }
            let waits: Vec<_> = registrations.iter_mut().map(|r| Box::pin(r.changed())).collect();
            let (change, _, _) = futures::future::select_all(waits).await;
            change.map_err(|_| io::Error::other("advertisement owner dropped"))?;
        }
    }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "advertisement readiness timeout"))?
}

/// Offline execution contract; failed steps may already have side effects.
/// Undo every attempted step, including the failing one, in reverse order.
/// The backend must also invalidate all routes when startup fails. Consuming
/// the backend makes cancellation drop the entire candidate, rather than
/// leaving a partially started group available for retry.
pub(crate) async fn transaction<B: Backend>(mut backend: B, plan: ActivationPlan) -> io::Result<B> {
    let steps = plan.steps;
    let expected_registrations = steps.iter().filter(|step| matches!(step, Step::Advertise(_))).count();
    let mut attempted = Vec::new();
    for step in steps {
        let result = if step == Step::RegisterBluetooth {
            let mut registrations = backend.registrations();
            if registrations.len() != expected_registrations {
                Err(io::Error::other("missing or extra advertisement registrations"))
            } else {
                match await_advertisements(&mut registrations, Duration::from_secs(2)).await {
                    Ok(()) => {
                        attempted.push(step);
                        match backend.apply(step).await {
                            Ok(()) if registrations.iter().all(|r| r.has_changed().is_ok()
                                && *r.borrow() == RegistrationStatus::Active) => Ok(()),
                            Ok(()) => Err(io::Error::other("advertisement readiness lost during Bluetooth registration")),
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                }
            }
        } else {
            attempted.push(step);
            backend.apply(step).await
        };
        if let Err(error) = result {
            backend.invalidate_routes();
            for attempted_step in attempted.into_iter().rev() {
                backend.undo(attempted_step).await;
            }
            return Err(error);
        }
    }
    Ok(backend)
}

pub(crate) trait Backend {
    async fn apply(&mut self, step: Step) -> io::Result<()>;
    fn registrations(&self) -> Vec<watch::Receiver<RegistrationStatus>>;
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
        registrations: Vec<watch::Sender<RegistrationStatus>>,
        lose_readiness_on_register: bool,
    }

    impl Backend for Fake {
        async fn apply(&mut self, step: Step) -> io::Result<()> {
            self.log.lock().unwrap().push(Event::Start(step));
            if self.fail == Some(step) { return Err(io::Error::other("injected failure")); }
            if step == Step::RegisterBluetooth && self.lose_readiness_on_register {
                self.registrations[0].send_replace(RegistrationStatus::Failed);
            }
            Ok(())
        }
        fn registrations(&self) -> Vec<watch::Receiver<RegistrationStatus>> {
            self.registrations.iter().map(|s| s.subscribe()).collect()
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
        assert_eq!(plan(&[(mac(2),mac(9)), (mac(1),mac(8))]).unwrap().steps(),
            [Step::Bind(mac(1)), Step::Bind(mac(2)), Step::Advertise(mac(1)),
             Step::Advertise(mac(2)), Step::RegisterBluetooth]);
    }

    #[tokio::test]
    async fn pending_registration_blocks_bluetooth_and_failure_rolls_back() {
        let plan0 = plan(&[(mac(1), mac(8)), (mac(2), mac(9))]).unwrap();
        let steps = plan0.steps().to_vec();
        let log = Arc::new(Mutex::new(Vec::new()));
        let a = watch::channel(RegistrationStatus::Active).0;
        let b = watch::channel(RegistrationStatus::Pending).0;
        let backend = Fake { lose_readiness_on_register: false, log: log.clone(), fail: None, registrations: vec![a.clone(),b.clone()] };
        let task = tokio::spawn(transaction(backend,plan0.clone()));
        tokio::task::yield_now().await;
        assert_eq!(*log.lock().unwrap(),steps[..4].iter().copied().map(Event::Start).collect::<Vec<_>>());
        // Earlier, already-active registration fails while later one pending.
        a.send_replace(RegistrationStatus::Failed);
        assert!(tokio::time::timeout(Duration::from_secs(1),task).await.unwrap().unwrap().is_err());
        let mut expected: Vec<_> = steps[..4].iter().copied().map(Event::Start).collect();
        expected.push(Event::RevokeAll);
        expected.extend(steps[..4].iter().rev().copied().map(Event::Stop));
        assert_eq!(*log.lock().unwrap(),expected);

        let log = Arc::new(Mutex::new(Vec::new()));
        let a = watch::channel(RegistrationStatus::Pending).0;
        let b = watch::channel(RegistrationStatus::Pending).0;
        let backend = Fake { lose_readiness_on_register: false, log: log.clone(), fail: None, registrations: vec![a.clone(),b.clone()] };
        let task = tokio::spawn(transaction(backend,plan0.clone()));
        tokio::task::yield_now().await;
        a.send_replace(RegistrationStatus::Active);
        tokio::task::yield_now().await;
        assert_eq!(log.lock().unwrap().len(),4);
        b.send_replace(RegistrationStatus::Active);
        assert!(tokio::time::timeout(Duration::from_secs(1),task).await.unwrap().unwrap().is_ok());
        assert_eq!(*log.lock().unwrap(),steps.into_iter().map(Event::Start).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn missing_registration_and_lost_readiness_during_start_are_rejected() {
        let plan0 = plan(&[(mac(1),mac(8)),(mac(2),mac(9))]).unwrap();
        let steps = plan0.steps().to_vec();
        for (count, lose_readiness, attempted_count) in [(1,false,4), (2,true,5)] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let backend = Fake {
                log: log.clone(),
                fail: None,
                registrations: (0..count).map(|_| watch::channel(RegistrationStatus::Active).0).collect(),
                lose_readiness_on_register: lose_readiness,
            };
            assert!(transaction(backend,plan0.clone()).await.is_err());
            let mut expected: Vec<_> = steps[..attempted_count].iter().copied().map(Event::Start).collect();
            expected.push(Event::RevokeAll);
            expected.extend(steps[..attempted_count].iter().rev().copied().map(Event::Stop));
            assert_eq!(*log.lock().unwrap(),expected);
        }
    }

    #[tokio::test]
    async fn readiness_rejects_timeout_and_dropped_owner() {
        let (owner,rx)=watch::channel(RegistrationStatus::Pending);
        assert_eq!(await_advertisements(&mut [rx.clone()],Duration::from_millis(10)).await.unwrap_err().kind(),io::ErrorKind::TimedOut);
        drop(owner);
        assert!(await_advertisements(&mut [rx],Duration::from_secs(1)).await.is_err());
    }

    #[tokio::test]
    async fn failure_at_each_stage_revokes_then_unwinds_in_reverse() {
        let plan0 = plan(&[(mac(2),mac(9)), (mac(1),mac(8))]).unwrap();
        let steps = plan0.steps().to_vec();
        for (i, failed) in steps.iter().copied().enumerate() {
            let log = Arc::new(Mutex::new(Vec::new()));
            let backend = Fake { lose_readiness_on_register: false, log: log.clone(), fail: Some(failed), registrations: vec![watch::channel(RegistrationStatus::Active).0, watch::channel(RegistrationStatus::Active).0] };
            assert!(transaction(backend, plan0.clone()).await.is_err());
            let mut expected: Vec<_> = steps[..=i].iter().copied().map(Event::Start).collect();
            expected.push(Event::RevokeAll);
            expected.extend(steps[..=i].iter().rev().copied().map(Event::Stop));
            assert_eq!(*log.lock().unwrap(), expected);
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        assert!(transaction(Fake { lose_readiness_on_register: false, log: log.clone(), fail: None, registrations: vec![watch::channel(RegistrationStatus::Active).0, watch::channel(RegistrationStatus::Active).0] }, plan0.clone()).await.is_ok());
        assert_eq!(*log.lock().unwrap(), steps.into_iter().map(Event::Start).collect::<Vec<_>>());
    }
}
