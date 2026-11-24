// Single-flight, latest-wins scheduler. Only the existing overlay owns the sink.
// No threads, encoder allocations, or protocol effects in this reducer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    epoch: u64,
    sequence: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Job<V> {
    pub ticket: Ticket,
    pub view: V,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    Present,
    Discard,
    Retry,
}
#[derive(Debug)]
pub struct RenderPolicy<V> {
    epoch: u64,
    sequence: u64,
    desired: Option<Job<V>>,
    running: Option<Ticket>,
    ready: Option<Ticket>,
    presented: Option<Ticket>,
}
impl<V: Clone + Eq> RenderPolicy<V> {
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            sequence: 0,
            desired: None,
            running: None,
            ready: None,
            presented: None,
        }
    }
    // None means overlay is not permitted to present any frame.
    // Do not clear running: a blocking encoder cannot be cancelled reliably.
    pub fn set_epoch(&mut self, epoch: u64) -> bool {
        if epoch <= self.epoch {
            return false;
        }
        self.epoch = epoch;
        self.sequence = 0;
        self.desired = None;
        self.ready = None;
        self.presented = None;
        true
    }
    pub fn request(&mut self, epoch: u64, view: V) -> bool {
        if epoch != self.epoch {
            return false;
        }
        if self.desired.as_ref().is_some_and(|j| j.view == view) {
            return false;
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            // Exhausted generation: invalidate presentation, require newer epoch.
            self.desired = None;
            self.ready = None;
            self.presented = None;
            return false;
        };
        self.sequence = sequence;
        self.desired = Some(Job {
            ticket: Ticket { epoch, sequence },
            view,
        });
        self.ready = None;
        self.presented = None;
        true
    }
    pub fn hide(&mut self, epoch: u64) -> bool {
        if epoch != self.epoch {
            return false;
        }
        self.desired = None;
        self.ready = None;
        self.presented = None;
        true
    }
    pub fn next(&mut self) -> Option<Job<V>> {
        if self.running.is_some() || self.ready.is_some() {
            return None;
        }
        let mut job = self.desired.clone()?;
        if self.presented == Some(job.ticket) {
            return None;
        }
        let sequence = match self.sequence.checked_add(1) {
            Some(sequence) => sequence,
            None => {
                self.desired = None;
                self.ready = None;
                self.presented = None;
                return None;
            }
        };
        self.sequence = sequence;
        job.ticket.sequence = sequence;
        self.desired = Some(job.clone());
        self.running = Some(job.ticket);
        Some(job)
    }
    // Call only when actual worker completion is observed, not when dropping a waiter.
    // The integration must recheck can_present immediately before sink submission.
    pub fn complete(&mut self, ticket: Ticket, encoded: bool) -> Completion {
        if self.running != Some(ticket) {
            return Completion::Discard;
        }
        self.running = None;
        if self.desired.as_ref().map(|j| j.ticket) != Some(ticket) {
            return Completion::Discard;
        }
        if !encoded {
            return Completion::Retry;
        }
        // A failed sink push must not mark the frame delivered.
        self.ready = Some(ticket);
        Completion::Present
    }
    pub fn can_present(&self, ticket: Ticket) -> bool {
        self.ready == Some(ticket) && self.desired.as_ref().map(|j| j.ticket) == Some(ticket)
    }
    pub fn sink_failed(&mut self, ticket: Ticket) -> bool {
        if !self.can_present(ticket) {
            return false;
        }
        self.ready = None;
        true
    }
    pub fn delivered(&mut self, ticket: Ticket) -> bool {
        if self.running.is_some() || !self.can_present(ticket) {
            return false;
        }
        self.ready = None;
        self.presented = Some(ticket);
        true
    }
    pub fn cached(&self) -> Option<Ticket> {
        self.presented
            .filter(|t| self.desired.as_ref().map(|j| j.ticket) == Some(*t))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalesces_burst_to_latest() {
        let mut s = RenderPolicy::new(1);
        s.request(1, 0);
        let a = s.next().unwrap();
        assert!(!s.can_present(a.ticket));
        assert!(!s.delivered(a.ticket));
        for i in 1..100 {
            assert!(s.request(1, i));
            assert!(s.next().is_none());
        }
        assert_eq!(s.complete(a.ticket, true), Completion::Discard);
        let b = s.next().unwrap();
        assert_eq!(b.view, 99);
        assert_eq!(s.complete(b.ticket, true), Completion::Present);
        assert!(s.delivered(b.ticket));
        assert!(s.next().is_none());
        assert!(!s.request(1, 99));
    }
    #[test]
    fn ownership_churn_keeps_one_encoder() {
        let mut s = RenderPolicy::new(1);
        s.request(1, 0);
        let a = s.next().unwrap();
        assert!(s.set_epoch(2));
        assert!(s.set_epoch(3));
        assert!(!s.request(1, 1));
        assert!(s.request(3, 2));
        assert!(s.next().is_none());
        assert_eq!(s.complete(a.ticket, true), Completion::Discard);
        assert_eq!(s.next().unwrap().view, 2);
    }
    #[test]
    fn hide_invalidates_completed_frame_before_submission() {
        let mut s = RenderPolicy::new(1);
        s.request(1, 0);
        let a = s.next().unwrap();
        assert_eq!(s.complete(a.ticket, true), Completion::Present);
        assert!(s.hide(1));
        assert!(!s.can_present(a.ticket));
        assert!(!s.delivered(a.ticket));
        assert!(s.cached().is_none());
        assert!(s.request(1, 0));
        assert_ne!(s.next().unwrap().ticket, a.ticket);
    }
    #[test]
    fn retry_on_encode_or_sink_failure() {
        let mut s = RenderPolicy::new(1);
        s.request(1, 0);
        let a = s.next().unwrap();
        assert_eq!(s.complete(a.ticket, false), Completion::Retry);
        let b = s.next().unwrap();
        assert_ne!(a.ticket, b.ticket);
        assert_eq!(s.complete(a.ticket, true), Completion::Discard);
        assert_eq!(s.complete(b.ticket, true), Completion::Present);
        // No delivered callback on failed sink.
        assert!(s.cached().is_none());
        assert!(s.next().is_none());
        assert!(s.sink_failed(b.ticket));
        assert!(s.next().is_some());
    }
    #[test]
    fn stale_completion_cannot_clear_new_job() {
        let mut s = RenderPolicy::new(1);
        s.request(1, 0);
        let a = s.next().unwrap();
        s.request(1, 1);
        s.complete(a.ticket, true);
        let b = s.next().unwrap();
        assert_eq!(s.complete(a.ticket, true), Completion::Discard);
        assert!(s.next().is_none());
        assert_eq!(s.complete(b.ticket, true), Completion::Present);
        assert!(s.delivered(b.ticket));
        assert_eq!(s.cached(), Some(b.ticket));
        s.request(1, 2);
        assert!(s.cached().is_none());
    }
    #[test]
    fn stale_epoch_and_overflow_fail_closed() {
        let mut s = RenderPolicy::new(4);
        assert!(!s.set_epoch(4));
        assert!(!s.set_epoch(3));
        assert!(!s.hide(3));
        s.sequence = u64::MAX;
        assert!(!s.request(4, 1));
        assert!(s.next().is_none());
        assert!(s.set_epoch(5));
        assert!(s.request(5, 1));
    }
}
