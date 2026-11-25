use super::{ConfigGate, Depacketizer, Error, Limits, StreamId, VideoClock, VideoFrame};
use std::time::{Duration, Instant};

/// A normalized compressed picture plus its local presentation time.
/// Carries no permission to display: the sink must independently enforce
/// source generation, parked/focus policy and transport invalidation.
#[derive(Debug)]
pub struct TimedFrame {
    pub epoch: u64,
    pub pts: Instant,
    pub frame: VideoFrame,
}

/// Single authenticated receiver generation. Holds no socket and queues
/// no completed frames. A caller must supply a bounded handoff channel.
/// Discontinuities latch failure, preventing reuse of old codec/clock state.
pub struct VideoIngress {
    epoch: u64,
    rtp: Depacketizer,
    codec: ConfigGate,
    clock: VideoClock,
    failed: bool,
}

impl VideoIngress {
    pub fn new(epoch: u64, stream: StreamId, limits: Limits, latency: Duration, max_skew: Duration) -> Result<Self, Error> {
        Ok(Self {
            epoch,
            rtp: Depacketizer::new(stream, limits),
            codec: ConfigGate::default(),
            clock: VideoClock::new(latency, max_skew)?,
            failed: false,
        })
    }

    pub fn invalidate(&mut self) {
        self.failed = true;
        self.rtp.reset();
        self.codec.reset();
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    /// Process a datagram from the already-authenticated receiver. Errors
    /// other than unrelated RTP traffic invalidate this generation.
    pub fn push(&mut self, epoch: u64, datagram: &[u8], now: Instant) -> Result<Option<TimedFrame>, Error> {
        if epoch != self.epoch {
            return Err(Error::Epoch);
        }
        if self.failed {
            return Err(Error::Epoch);
        }
        let result = self.process(datagram, now);
        if result
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::ForeignStream | Error::PayloadType))
        {
            self.invalidate();
        }
        result
    }

    fn process(&mut self, datagram: &[u8], now: Instant) -> Result<Option<TimedFrame>, Error> {
        let Some(unit) = self.rtp.push(datagram)? else {
            return Ok(None);
        };
        let Some(frame) = self.codec.push(unit)? else {
            return Ok(None);
        };
        let pts = self.clock.map(frame.timestamp(), now)?;
        Ok(Some(TimedFrame {
            epoch: self.epoch,
            pts,
            frame,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::h264::tests::fixture_nals;
    use super::super::rtp::tests::{packet, stap};
    use super::*;

    #[test]
    fn pipeline_and_discontinuity_latch() {
        let now = Instant::now();
        let mut ingress = VideoIngress::new(
            7,
            StreamId::new(42, 96).unwrap(),
            Limits::default(),
            Duration::from_millis(75),
            Duration::from_millis(500),
        )
        .unwrap();
        let n = fixture_nals();
        let start: Vec<_> = n
            .iter()
            .copied()
            .filter(|n| matches!(n[0] & 31, 7 | 8 | 5))
            .collect();
        let delta: Vec<_> = n.iter().copied().filter(|n| n[0] & 31 == 1).collect();
        assert!(
            ingress
                .push(7, &packet(0, 0, true, &[0x41, 1]), now)
                .unwrap()
                .is_none()
        );
        let f = ingress
            .push(7, &packet(1, 3000, true, &stap(&start)), now)
            .unwrap()
            .unwrap();
        assert_eq!(f.epoch, 7);
        assert_eq!(f.pts, now + Duration::from_millis(75));
        assert!(f.frame.is_keyframe());
        assert_eq!(
            ingress
                .push(6, &packet(2, 6000, true, &stap(&delta)), now)
                .unwrap_err(),
            Error::Epoch
        );
        assert!(!ingress.is_failed());
        let f = ingress
            .push(7, &packet(2, 6000, true, &stap(&delta)), now + Duration::from_millis(33))
            .unwrap()
            .unwrap();
        assert!(!f.frame.is_keyframe());
        assert_eq!(
            ingress
                .push(7, &packet(4, 9000, true, &stap(&delta)), now)
                .unwrap_err(),
            Error::Sequence
        );
        assert!(ingress.is_failed());
        assert_eq!(
            ingress
                .push(7, &packet(5, 12000, true, &stap(&start)), now)
                .unwrap_err(),
            Error::Epoch
        );
    }

    #[test]
    fn fuzz_malformed_rtp_never_panics_or_exceeds_budget() {
        let mut seed = 7u64;
        let stream = StreamId::new(42, 96).unwrap();
        for len in 0..512 {
            let mut data = vec![0; len];
            for b in &mut data {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *b = seed as u8;
            }
            if data.len() >= 12 {
                data[..12].copy_from_slice(&packet(1, 100, true, &[]));
            }
            let mut dep = Depacketizer::new(stream, Limits::new(1024, 8, 8).unwrap());
            dep.push(&packet(0, 0, true, &[0x41, 1])).unwrap();
            let _ = dep.push(&data);
            assert!(dep.buffered_bytes() <= 1024);
        }
    }
}
