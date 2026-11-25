//! Bounded decoded PCM handoff. The source owner supplies authenticated
//! sample timestamps mapped into the same monotonic domain as video.
use super::{AuthorityReader, Error};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_BLOCK_FRAMES: usize = 2048;
const MAX_BLOCKS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u8,
}
impl PcmFormat {
    pub fn matched(source: Self, car: Self) -> Result<Self, Error> {
        if source != car || !matches!(source.rate, 44100 | 48000) || source.channels != 2 {
            return Err(Error::Unsupported);
        }
        Ok(source)
    }
}

/// Anchored, wrap-aware RTP sample counter. No arrival-time substitute.
pub struct AudioTimeline {
    rate: u32,
    next: u32,
    frames: u64,
    origin: Instant,
}
impl AudioTimeline {
    pub fn new(format: PcmFormat, rtp_timestamp: u32, pts: Instant) -> Result<Self, Error> {
        PcmFormat::matched(format, format)?;
        Ok(Self {
            rate: format.rate,
            next: rtp_timestamp,
            frames: 0,
            origin: pts,
        })
    }
    pub fn advance(&mut self, rtp_timestamp: u32, frames: usize) -> Result<Instant, Error> {
        if rtp_timestamp != self.next {
            return Err(Error::Timestamp);
        }
        if !(1..=MAX_BLOCK_FRAMES).contains(&frames) {
            return Err(Error::Budget);
        }
        let ns = (u128::from(self.frames) * 1_000_000_000) / u128::from(self.rate);
        let pts = self
            .origin
            .checked_add(Duration::from_nanos(u64::try_from(ns).map_err(|_| Error::Clock)?))
            .ok_or(Error::Clock)?;
        self.frames = self.frames.checked_add(frames as u64).ok_or(Error::Clock)?;
        self.next = self.next.wrapping_add(frames as u32);
        Ok(pts)
    }
}

pub struct TimedPcm {
    pub pts: Instant,
    samples: Box<[i16]>,
}
impl TimedPcm {
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }
}

/// One owner; no detached sample buffer or acknowledgement at enqueue.
/// On any failed write, expiry, or discontinuity, discard the entire
/// queue. A transport holding accepted samples still requires teardown.
pub struct AudioHandoff {
    authority: AuthorityReader,
    epoch: u64,
    format: PcmFormat,
    queue: VecDeque<TimedPcm>,
    frames: usize,
    max_frames: usize,
    max_age: Duration,
    last_end: Option<Instant>,
    terminal: bool,
}
impl AudioHandoff {
    pub fn new(format: PcmFormat, authority: AuthorityReader, now: Instant, max_age: Duration) -> Result<Self, Error> {
        PcmFormat::matched(format, format)?;
        if max_age.is_zero() || max_age > Duration::from_millis(100) {
            return Err(Error::Budget);
        }
        let epoch = authority.current(now)?.epoch;
        let max_frames = (max_age.as_nanos() * u128::from(format.rate) / 1_000_000_000) as usize;
        Ok(Self {
            authority,
            epoch,
            format,
            queue: VecDeque::with_capacity(MAX_BLOCKS),
            frames: 0,
            max_frames,
            max_age,
            last_end: None,
            terminal: false,
        })
    }
    pub fn authority(&self) -> &AuthorityReader {
        &self.authority
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn terminal(&self) -> bool {
        self.terminal
    }
    pub fn queued_frames(&self) -> usize {
        self.frames
    }
    pub fn revoke(&mut self) {
        self.terminal = true;
        self.queue.clear();
        self.frames = 0;
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        let result = if self.terminal
            || !self
                .authority
                .current(now)
                .is_ok_and(|a| a.epoch == self.epoch)
        {
            Err(Error::Permission)
        } else if self
            .queue
            .front()
            .is_some_and(|p| now.saturating_duration_since(p.pts) >= self.max_age)
        {
            Err(Error::Clock)
        } else {
            Ok(())
        };
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn push(&mut self, pts: Instant, samples: Vec<i16>, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        let frames = samples.len() / 2;
        let result = if samples.len() % 2 != 0
            || !(1..=MAX_BLOCK_FRAMES).contains(&frames)
            || samples.capacity() > self.max_frames * 2
            || self.queue.len() >= MAX_BLOCKS
            || self.frames + frames > self.max_frames
        {
            Err(Error::Budget)
        } else if now.saturating_duration_since(pts) >= self.max_age || pts.saturating_duration_since(now) > self.max_age {
            Err(Error::Clock)
        } else {
            let end = pts.checked_add(Duration::from_nanos((frames as u64 * 1_000_000_000) / u64::from(self.format.rate)));
            match end {
                Some(end) if self.last_end.is_none_or(|prev| pts >= prev) => {
                    self.last_end = Some(end);
                    self.frames += frames;
                    self.queue.push_back(TimedPcm {
                        pts,
                        samples: samples.into_boxed_slice(),
                    });
                    Ok(())
                }
                _ => Err(Error::Timestamp),
            }
        };
        if result.is_err() {
            self.revoke();
        }
        result
    }
    /// Deliver a whole due block synchronously to a bounded sink. The
    /// sink must check the generation again at its actual wire write.
    /// Do not use this callback as an asynchronous queue.
    pub fn deliver_due(&mut self, now: Instant, write: impl FnOnce(u64, &TimedPcm) -> Result<(), Error>) -> Result<bool, Error> {
        self.tick(now)?;
        if self.queue.front().is_none_or(|p| p.pts > now) {
            return Ok(false);
        }
        let p = self.queue.pop_front().unwrap();
        self.frames -= p.samples.len() / 2;
        let result = self.authority.current(now).and_then(|a| {
            if a.epoch == self.epoch {
                write(self.epoch, &p)
            } else {
                Err(Error::Epoch)
            }
        });
        if result.is_err() {
            self.revoke();
        }
        result.map(|_| true)
    }
}
#[cfg(test)]
mod tests {
    use super::super::{Authority, AuthorityPublisher, Eligibility};
    use super::*;
    fn format() -> PcmFormat {
        PcmFormat { rate: 48000, channels: 2 }
    }
    fn authority(now: Instant) -> (AuthorityPublisher, AuthorityReader) {
        AuthorityPublisher::new(
            Authority {
                epoch: 8,
                observed_at: now,
                eligibility: Eligibility::Eligible,
            },
            now,
        )
        .unwrap()
    }
    #[test]
    fn format_match_and_wrap_without_fractional_drift() {
        let now = Instant::now();
        assert!(PcmFormat::matched(format(), PcmFormat { rate: 44100, channels: 2 }).is_err());
        let mut t = AudioTimeline::new(format(), u32::MAX - 1, now).unwrap();
        assert_eq!(t.advance(u32::MAX - 1, 2), Ok(now));
        assert_eq!(t.advance(0, 478), Ok(now + Duration::from_nanos(41666)));
        assert_eq!(t.advance(478, 480), Ok(now + Duration::from_millis(10)));
        assert_eq!(t.advance(959, 1), Err(Error::Timestamp));
    }
    #[test]
    fn due_order_and_revocation() {
        let now = Instant::now();
        let (mut tx, rx) = authority(now);
        let mut q = AudioHandoff::new(format(), rx, now, Duration::from_millis(75)).unwrap();
        q.push(now + Duration::from_millis(10), vec![1, -1], now)
            .unwrap();
        assert_eq!(q.deliver_due(now, |_, _| panic!("early write")), Ok(false));
        assert_eq!(
            q.deliver_due(now + Duration::from_millis(10), |epoch, p| {
                assert_eq!(epoch, 8);
                assert_eq!(p.samples(), &[1, -1]);
                Ok(())
            }),
            Ok(true)
        );
        q.push(now + Duration::from_millis(11), vec![2, 3], now)
            .unwrap();
        tx.revoke();
        assert_eq!(
            q.deliver_due(now + Duration::from_millis(11), |_, _| panic!("revoked write")),
            Err(Error::Permission)
        );
        assert_eq!(q.queued_frames(), 0);
        assert!(q.terminal());
    }
    #[test]
    fn budget_or_expiry_discards_everything() {
        let now = Instant::now();
        let (_tx, rx) = authority(now);
        let mut q = AudioHandoff::new(format(), rx, now, Duration::from_millis(10)).unwrap();
        q.push(now, vec![0; 960], now).unwrap();
        assert_eq!(q.push(now + Duration::from_millis(10), vec![0; 2], now), Err(Error::Budget));
        assert_eq!(q.queued_frames(), 0);
        let (_tx, rx) = authority(now);
        let mut q = AudioHandoff::new(format(), rx, now, Duration::from_millis(10)).unwrap();
        q.push(now, vec![0; 2], now).unwrap();
        assert_eq!(q.tick(now + Duration::from_millis(10)), Err(Error::Clock));
    }
}
