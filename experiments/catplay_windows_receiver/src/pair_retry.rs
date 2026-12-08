//! Deterministic bounded retry schedule for transient pairing queries.
//! It never authorizes a peer; only a fresh successful query does.
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct PairRetry {
    started: Option<Instant>,
    next: Option<Instant>,
    failures: u32,
}

impl PairRetry {
    pub fn waiting(&self) -> bool { self.started.is_some() }
    pub fn due(&self, now: Instant) -> bool { self.next.is_none_or(|next| now >= next) }
    pub fn expired(&self, now: Instant) -> bool {
        self.started.is_some_and(|start| now.saturating_duration_since(start) >= Duration::from_secs(120))
    }
    pub fn failed(&mut self, now: Instant) {
        self.started.get_or_insert(now);
        let seconds = (1u64 << self.failures.min(4)).min(10);
        self.failures = self.failures.saturating_add(1);
        self.next = Some(now + Duration::from_secs(seconds));
    }
    pub fn reset(&mut self) { *self = Self::default(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_backoff_and_reset() {
        let start = Instant::now();
        let mut retry = PairRetry::default();
        assert!(retry.due(start) && !retry.waiting());
        let mut now = start;
        for seconds in [1, 2, 4, 8, 10, 10] {
            retry.failed(now);
            assert!(retry.waiting() && !retry.due(now));
            assert!(!retry.due(now + Duration::from_secs(seconds) - Duration::from_millis(1)));
            now += Duration::from_secs(seconds);
            assert!(retry.due(now));
        }
        assert!(!retry.expired(start + Duration::from_secs(119)));
        assert!(retry.expired(start + Duration::from_secs(120)));
        retry.reset();
        assert!(!retry.waiting() && retry.due(now) && !retry.expired(now));
        retry.failed(now);
        assert!(retry.due(now + Duration::from_secs(1)));
    }
}
