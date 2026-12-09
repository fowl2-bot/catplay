//! Startup-only, ordered fallback. No timer or discovery advertisement grants
//! permission to change peers. A successful session permanently disarms the
//! startup plan; subsequent reconnects stay pinned to the selected phone.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub address: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    Unconfirmed,
    PagingWindowElapsed,
    PageSucceeded,
}

#[derive(Debug)]
pub struct Plan {
    order: Vec<Candidate>,
    index: usize,
    armed: bool,
    pending: bool,
}

impl Plan {
    /// The initially resolved identity may not be the first preference (e.g.
    /// an earlier saved phone is no longer paired). Never revisit earlier
    /// candidates, add candidates mid-run, or wrap the order.
    pub fn new(order: Vec<Candidate>, selected: &Candidate) -> Option<Self> {
        let index = order.iter().position(|p| p == selected)?;
        if index + 1 >= order.len() { return None; }
        Some(Self { order, index, armed: true, pending: false })
    }

    pub fn current(&self) -> &Candidate { &self.order[self.index] }

    pub fn has_next(&self) -> bool {
        self.armed && self.index + 1 < self.order.len()
    }

    pub fn cancel(&mut self) {
        self.armed = false;
        self.pending = false;
    }

    pub fn observe_session(&mut self, active: bool) {
        if active { self.cancel(); }
    }

    /// A real paging retry deadline is required. Mere advertisement absence,
    /// startup delay, query failure, or a successful page cannot advance.
    pub fn request(&mut self, peer: &Candidate, outcome: Attempt, active: bool) -> bool {
        self.observe_session(active);
        if !self.armed || self.pending || self.order.get(self.index) != Some(peer)
            || self.index + 1 >= self.order.len() || outcome != Attempt::PagingWindowElapsed {
            return false;
        }
        self.pending = true;
        true
    }

    /// Commit only after the old receiver has confirmed clean shutdown and the
    /// exact persisted opt-in order is reread. The caller must separately
    /// verify pairing and pin the resulting identity before launching.
    pub fn stopped(&mut self, confirmed: bool, current_order: &[Candidate]) -> Option<Candidate> {
        if !self.armed || !std::mem::take(&mut self.pending) { return None; }
        if !confirmed || current_order != self.order.as_slice() {
            self.cancel();
            return None;
        }
        self.index += 1;
        self.order.get(self.index).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn peer(n: u64) -> Candidate {
        Candidate { id: format!("id-{n}"), name: format!("phone {n}"), address: n }
    }
    #[test]
    fn advances_once_per_failed_attempt_without_wrapping() {
        let order = vec![peer(1),peer(2),peer(3)];
        let mut p = Plan::new(order.clone(), &peer(1)).unwrap();
        assert!(!p.request(&peer(2),Attempt::PagingWindowElapsed,false));
        assert!(!p.request(&peer(1),Attempt::Unconfirmed,false));
        assert!(!p.request(&peer(1),Attempt::PageSucceeded,false));
        assert!(p.request(&peer(1),Attempt::PagingWindowElapsed,false));
        assert!(!p.request(&peer(1),Attempt::PagingWindowElapsed,false));
        assert_eq!(p.stopped(true,&order),Some(peer(2)));
        assert_eq!(p.stopped(true,&order),None);
        assert!(p.request(&peer(2),Attempt::PagingWindowElapsed,false));
        assert_eq!(p.stopped(true,&order),Some(peer(3)));
        assert!(!p.request(&peer(3),Attempt::PagingWindowElapsed,false));
    }
    #[test]
    fn active_or_previous_session_and_manual_override_disarm() {
        let order=vec![peer(1),peer(2)];
        let mut p=Plan::new(order.clone(),&peer(1)).unwrap();
        assert!(!p.request(&peer(1),Attempt::PagingWindowElapsed,true));
        assert!(!p.request(&peer(1),Attempt::PagingWindowElapsed,false));
        let mut p=Plan::new(order.clone(),&peer(1)).unwrap();
        assert!(p.request(&peer(1),Attempt::PagingWindowElapsed,false));
        p.observe_session(true);
        assert_eq!(p.stopped(true,&order),None);
        let mut p=Plan::new(order.clone(),&peer(1)).unwrap();
        p.cancel();
        assert!(!p.request(&peer(1),Attempt::PagingWindowElapsed,false));
    }
    #[test]
    fn shutdown_and_identity_or_policy_changes_fail_closed() {
        let order=vec![peer(1),peer(2)];
        for (confirmed, current) in [
            (false,order.clone()),
            (true,vec![]),
            (true,vec![peer(2),peer(1)]),
            (true,vec![peer(1),Candidate{address:99,..peer(2)}]),
        ] {
            let mut p=Plan::new(order.clone(),&peer(1)).unwrap();
            assert!(p.request(&peer(1),Attempt::PagingWindowElapsed,false));
            assert_eq!(p.stopped(confirmed,&current),None);
            assert!(!p.request(&peer(1),Attempt::PagingWindowElapsed,false));
        }
    }
    #[test]
    fn initially_skipped_candidates_stay_skipped() {
        let order=vec![peer(1),peer(2),peer(3)];
        assert!(Plan::new(order.clone(),&peer(3)).is_none());
        assert!(Plan::new(order.clone(),&peer(4)).is_none());
        let mut p=Plan::new(order.clone(),&peer(2)).unwrap();
        assert!(p.request(&peer(2),Attempt::PagingWindowElapsed,false));
        assert_eq!(p.stopped(true,&order),Some(peer(3)));
    }
}
