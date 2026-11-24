use super::{Error, TimedFrame};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Outcome of invalidating this source. TransportResetRequired is not an
/// acknowledgment that the head unit has already cleared the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalidation {
    Discarded,
    TransportResetRequired,
}

/// Bounded one-writer handoff for a single source generation. Caller must
/// serialize access with the actual transport owner and check trusted vehicle
/// permission before every write. There is no socket or permission authority
/// here. A generation is permanently failed after overflow/discontinuity.
/// At most one item is handed to the serializer at a time; its retained
/// frame bytes continue counting against the budget until acknowledged.
/// Serialized TCP bytes need a separate transport-level budget.
pub struct HandoffQueue {
    epoch: u64,
    max_frames: usize,
    max_bytes: usize,
    max_skew: Duration,
    pending: VecDeque<TimedFrame>,
    inflight: Option<(Instant, usize)>,
    retained: usize,
    last_pts: Option<Instant>,
    delivered: bool,
    failed: bool,
}

impl HandoffQueue {
    pub fn new(epoch: u64, max_frames: usize, max_bytes: usize, max_skew: Duration) -> Result<Self, Error> {
        if !(1..=8).contains(&max_frames) || !(1..=8 * 1024 * 1024).contains(&max_bytes) {
            return Err(Error::Budget);
        }
        if max_skew.is_zero() || max_skew > Duration::from_secs(2) {
            return Err(Error::Clock);
        }
        Ok(Self {
            epoch,
            max_frames,
            max_bytes,
            max_skew,
            pending: VecDeque::with_capacity(max_frames),
            inflight: None,
            retained: 0,
            last_pts: None,
            delivered: false,
            failed: false,
        })
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained
    }
    pub fn is_failed(&self) -> bool {
        self.failed
    }

    pub fn invalidate(&mut self) -> Invalidation {
        self.failed = true;
        self.pending.clear();
        // The consumer still owns any in-flight allocation; do not claim
        // it has been released merely because this queue is invalidated.
        self.retained = self.inflight.map_or(0, |(_, bytes)| bytes);
        if self.delivered {
            Invalidation::TransportResetRequired
        } else {
            Invalidation::Discarded
        }
    }

    fn check_time(&self, pts: Instant, now: Instant) -> Result<(), Error> {
        if pts
            .saturating_duration_since(now)
            .max(now.saturating_duration_since(pts))
            > self.max_skew
        {
            return Err(Error::Clock);
        }
        Ok(())
    }

    pub fn enqueue(&mut self, frame: TimedFrame, now: Instant) -> Result<(), Error> {
        if self.failed || frame.epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = self.enqueue_inner(frame, now);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn enqueue_inner(&mut self, frame: TimedFrame, now: Instant) -> Result<(), Error> {
        self.check_time(frame.pts, now)?;
        if let Some(last) = self.last_pts {
            if frame.pts <= last {
                return Err(Error::Clock);
            }
        } else if !frame.frame.is_keyframe() {
            return Err(Error::KeyframeRequired);
        }
        let total = self
            .retained
            .checked_add(frame.frame.retained_bytes())
            .ok_or(Error::Budget)?;
        if self.pending.len() + usize::from(self.inflight.is_some()) >= self.max_frames || total > self.max_bytes {
            return Err(Error::Budget);
        }
        self.last_pts = Some(frame.pts);
        self.retained = total;
        self.pending.push_back(frame);
        Ok(())
    }

    /// Transfer ownership to the serializer. Caller must recheck epoch and
    /// actual vehicle permission before serialization/write. On failure
    /// it must invalidate this queue and act on the transport reset outcome.
    pub fn take(&mut self, now: Instant) -> Result<Option<TimedFrame>, Error> {
        if self.failed {
            return Err(Error::Epoch);
        }
        if self.inflight.is_some() {
            return Ok(None);
        }
        if let Some(front) = self.pending.front() {
            if let Err(e) = self.check_time(front.pts, now) {
                self.invalidate();
                return Err(e);
            }
        }
        let Some(frame) = self.pending.pop_front() else {
            return Ok(None);
        };
        self.inflight = Some((frame.pts, frame.frame.retained_bytes()));
        self.delivered = true;
        Ok(Some(frame))
    }

    /// Check the exact frame that is still owned by the serializer.
    pub(super) fn check_inflight(&self, epoch: u64, pts: Instant, now: Instant) -> Result<(), Error> {
        if self.failed || epoch != self.epoch || self.inflight.map(|(p, _)| p) != Some(pts) {
            return Err(Error::Epoch);
        }
        self.check_time(pts, now)
    }

    /// Acknowledge only after the consumer no longer retains the frame and
    /// its serialization bytes. If revoked, this releases accounting but
    /// cannot reactivate the source or acknowledge safe display.
    pub fn acknowledge_release(&mut self, epoch: u64, pts: Instant) -> Result<(), Error> {
        if epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let (expected_pts, bytes) = self.inflight.ok_or(Error::Epoch)?;
        if pts != expected_pts {
            return Err(Error::Epoch);
        }
        self.inflight = None;
        self.retained -= bytes;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Limits, StreamId, VideoIngress,
        h264::tests::fixture_nals,
        rtp::tests::{packet, stap},
    };
    use super::*;

    fn frames(now: Instant) -> (TimedFrame, TimedFrame) {
        let n = fixture_nals();
        let start: Vec<_> = n
            .iter()
            .copied()
            .filter(|n| matches!(n[0] & 31, 7 | 8 | 5))
            .collect();
        let delta: Vec<_> = n.iter().copied().filter(|n| n[0] & 31 == 1).collect();
        let mut i = VideoIngress::new(
            9,
            StreamId::new(42, 96).unwrap(),
            Limits::default(),
            Duration::ZERO,
            Duration::from_millis(500),
        )
        .unwrap();
        i.push(9, &packet(0, 0, true, &[0x41, 1]), now).unwrap();
        let a = i
            .push(9, &packet(1, 3000, true, &stap(&start)), now)
            .unwrap()
            .unwrap();
        let b = i
            .push(9, &packet(2, 6000, true, &stap(&delta)), now + Duration::from_millis(33))
            .unwrap()
            .unwrap();
        (a, b)
    }
    fn queue(max_frames: usize) -> HandoffQueue {
        HandoffQueue::new(9, max_frames, 1024 * 1024, Duration::from_millis(500)).unwrap()
    }
    #[test]
    fn inflight_counts_until_release() {
        let now = Instant::now();
        let (a, b) = frames(now);
        let size = a.frame.retained_bytes();
        let mut q = queue(1);
        q.enqueue(a, now).unwrap();
        let out = q.take(now).unwrap().unwrap();
        assert_eq!(q.retained_bytes(), size);
        assert!(q.take(now).unwrap().is_none());
        assert_eq!(q.enqueue(b, now), Err(Error::Budget));
        assert!(q.is_failed());
        assert_eq!(q.invalidate(), Invalidation::TransportResetRequired);
        assert_eq!(q.retained_bytes(), size);
        let pts = out.pts;
        drop(out);
        q.acknowledge_release(9, pts).unwrap();
        assert_eq!(q.retained_bytes(), 0);
        assert!(q.take(now).is_err());
    }
    #[test]
    fn release_then_next_frame() {
        let now = Instant::now();
        let (a, b) = frames(now);
        let mut q = queue(2);
        q.enqueue(a, now).unwrap();
        q.enqueue(b, now).unwrap();
        let a = q.take(now).unwrap().unwrap();
        assert!(a.frame.is_keyframe());
        let first = a.pts;
        drop(a);
        q.acknowledge_release(9, first).unwrap();
        let b = q.take(now).unwrap().unwrap();
        assert!(!b.frame.is_keyframe());
        let second = b.pts;
        assert_eq!(q.acknowledge_release(9, first), Err(Error::Epoch));
        drop(b);
        q.acknowledge_release(9, second).unwrap();
        assert_eq!(q.retained_bytes(), 0);
        assert_eq!(q.invalidate(), Invalidation::TransportResetRequired);
    }
    #[test]
    fn stale_pending_is_discarded_without_transport_reset() {
        let now = Instant::now();
        let (a, _) = frames(now);
        let mut q = queue(2);
        q.enqueue(a, now).unwrap();
        assert_eq!(q.take(now + Duration::from_secs(1)).unwrap_err(), Error::Clock);
        assert_eq!(q.invalidate(), Invalidation::Discarded);
        assert_eq!(q.retained_bytes(), 0);
    }
    #[test]
    fn initial_delta_and_wrong_epoch() {
        let now = Instant::now();
        let (mut a, b) = frames(now);
        let mut q = queue(2);
        a.epoch = 8;
        assert_eq!(q.enqueue(a, now), Err(Error::Epoch));
        assert!(!q.is_failed());
        assert_eq!(q.enqueue(b, now), Err(Error::KeyframeRequired));
        assert!(q.is_failed());
    }
}
