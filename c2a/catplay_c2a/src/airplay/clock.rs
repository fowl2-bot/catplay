use super::Error;
use std::time::{Duration, Instant};

/// Relative RTP 90 kHz clock with wrap handling and fractional carry.
/// Not a shared audio/video clock. Recreate it for each authenticated epoch.
pub struct VideoClock {
    latency: Duration,
    max_skew: Duration,
    last: Option<(u32, Instant, u64)>,
}

impl VideoClock {
    pub fn new(latency: Duration, max_skew: Duration) -> Result<Self, Error> {
        if latency > max_skew || max_skew > Duration::from_secs(2) {
            return Err(Error::Clock);
        }
        Ok(Self {
            latency,
            max_skew,
            last: None,
        })
    }

    pub fn map(&mut self, timestamp: u32, now: Instant) -> Result<Instant, Error> {
        let (pts, remainder) = if let Some((last, pts, remainder)) = self.last {
            let delta = timestamp.wrapping_sub(last);
            if delta == 0 || delta > 90_000 {
                return Err(Error::Clock);
            }
            let scaled = u64::from(delta) * 1_000_000_000 + remainder;
            let pts = pts
                .checked_add(Duration::from_nanos(scaled / 90_000))
                .ok_or(Error::Clock)?;
            (pts, scaled % 90_000)
        } else {
            (now.checked_add(self.latency).ok_or(Error::Clock)?, 0)
        };
        if pts
            .saturating_duration_since(now)
            .max(now.saturating_duration_since(pts))
            > self.max_skew
        {
            return Err(Error::Clock);
        }
        self.last = Some((timestamp, pts, remainder));
        Ok(pts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrap_fraction_and_transactional_failure() {
        let now = Instant::now();
        let mut c = VideoClock::new(Duration::ZERO, Duration::from_millis(500)).unwrap();
        assert_eq!(c.map(u32::MAX, now).unwrap(), now);
        assert_eq!(c.map(0, now).unwrap(), now + Duration::from_nanos(11111));
        assert_eq!(c.map(0, now), Err(Error::Clock));
        assert_eq!(c.map(89999, now + Duration::from_secs(1)).unwrap(), now + Duration::from_secs(1));
    }
    #[test]
    fn rejects_excessive_skew() {
        let now = Instant::now();
        let mut c = VideoClock::new(Duration::ZERO, Duration::from_millis(500)).unwrap();
        c.map(100, now).unwrap();
        assert_eq!(c.map(90_100, now), Err(Error::Clock));
    }
}
