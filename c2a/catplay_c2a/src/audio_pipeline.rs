//! Observation of the PCM proxy's two SPSC queues, not audio samples.
//! Neither queue occupancy nor a ring overflow backlog proves audible
//! latency, speaker dropout, packet loss, or a hardware XRUN.
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioPipelineV1 {
    pub schema_version: u8,
    pub sampled_at: String,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub source_queued_ms: u32,
    pub output_queued_ms: u32,
    pub source_capacity_ms: u32,
    pub output_capacity_ms: u32,
    pub source_overflow_samples: u32,
    pub output_overflow_samples: u32,
    /// Timeline positions advanced, including silent gaps (not exclusively PCM).
    pub transferred_timeline_samples: u64,
    pub transfer_ready: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct QueueObservation {
    pub source_queued: usize,
    pub output_queued: usize,
    pub source_capacity: usize,
    pub output_capacity: usize,
    pub source_overflow: usize,
    pub output_overflow: usize,
    /// Cumulative timeline samples advanced since this stream began. The
    /// worker preserves increments between deliberately throttled reports.
    pub transferred: u64,
    pub ready: bool,
}
impl AudioPipelineV1 {
    /// Encode *actually observed* SPSC ring stats in milliseconds, not a
    /// guessed latency or a configured buffering target. `rate * channels`
    /// converts interleaved sample counts to duration without float/overflow.
    pub(crate) fn from_observation(stamp: String, rate: u32, channels: u32, v: QueueObservation, total: u64) -> Option<Self> {
        if !(8000..=192000).contains(&rate) || !(1..=8).contains(&channels) {
            return None;
        }
        let divisor = u64::from(rate) * u64::from(channels);
        let ms = |count: usize| -> Option<u32> {
            let value = (count as u64).checked_mul(1000)?.checked_div(divisor)?;
            u32::try_from(value).ok().filter(|value| *value <= 20000)
        };
        // Invalidly large monotonic counters are unavailable, not a
        // saturated exact-looking number that a dashboard might misread.
        if total > 1_000_000_000_000 || v.source_overflow > 1_000_000_000 || v.output_overflow > 1_000_000_000 {
            return None;
        }
        Some(Self {
            schema_version: 1,
            sampled_at: stamp,
            sample_rate_hz: rate,
            channels,
            source_queued_ms: ms(v.source_queued.min(v.source_capacity))?,
            output_queued_ms: ms(v.output_queued.min(v.output_capacity))?,
            source_capacity_ms: ms(v.source_capacity)?,
            output_capacity_ms: ms(v.output_capacity)?,
            source_overflow_samples: u32::try_from(v.source_overflow).ok()?,
            output_overflow_samples: u32::try_from(v.output_overflow).ok()?,
            transferred_timeline_samples: total,
            transfer_ready: v.ready,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_ring_occupancy_converts_interleaved_samples_into_ms() {
        let doc = AudioPipelineV1::from_observation(
            "2026-11-25T00:00:00Z".into(),
            48000,
            2,
            QueueObservation {
                source_queued: 1920,
                output_queued: 960,
                source_capacity: 9600,
                output_capacity: 4800,
                source_overflow: 144,
                output_overflow: 0,
                transferred: 960,
                ready: true,
            },
            960,
        )
        .unwrap();
        assert_eq!(doc.source_queued_ms, 20);
        assert_eq!(doc.output_queued_ms, 10);
        assert_eq!(doc.source_capacity_ms, 100);
        assert_eq!(doc.output_capacity_ms, 50);
        assert_eq!(doc.source_overflow_samples, 144);
        assert_eq!(doc.transferred_timeline_samples, 960);
        let value = serde_json::to_value(&doc).unwrap();
        assert!(value.get("microphone").is_none());
        assert!(value.get("underruns").is_none(), "no speaker underruns inferred from queues");
        assert!(value.get("device_name").is_none());
    }

    #[test]
    fn impossible_or_overlarge_measurements_are_discarded_not_fabricated() {
        assert!(AudioPipelineV1::from_observation("X".into(), 0, 2, QueueObservation::default(), 0).is_none());
        assert!(AudioPipelineV1::from_observation("X".into(), 48000, 0, QueueObservation::default(), 0).is_none());
        assert!(
            AudioPipelineV1::from_observation(
                "X".into(),
                48000,
                2,
                QueueObservation {
                    source_capacity: usize::MAX,
                    ..Default::default()
                },
                0
            )
            .is_none()
        );
        let huge = AudioPipelineV1::from_observation(
            "X".into(),
            48000,
            2,
            QueueObservation {
                source_queued: 200,
                source_capacity: 100,
                source_overflow: 999,
                output_capacity: 10,
                ..Default::default()
            },
            0,
        )
        .unwrap();
        assert_eq!(huge.source_queued_ms, 1, "occupancy must be bounded by physical ring capacity");
        let long_lived = AudioPipelineV1::from_observation("X".into(), 48000, 2, QueueObservation::default(), 5_000_000_000).unwrap();
        assert_eq!(
            long_lived.transferred_timeline_samples, 5_000_000_000,
            "long-lived ARM32 streams must retain exact u64 counters"
        );
    }
}
