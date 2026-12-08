use serde::{Deserialize, Serialize};

pub const HISTOGRAM_BUCKETS: usize = 16;

/// Fixed-space duration/count accumulator. Bucket zero covers zero and one;
/// bucket `i` (1 through 14) covers `2^i` through `2^(i+1) - 1`, and bucket
/// 15 covers all values greater than or equal to `2^15` (the overflow bin).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CounterHistogram {
    pub count: u64,
    pub sum: u64,
    pub max: u64,
    pub histogram: [u32; HISTOGRAM_BUCKETS],
}

impl CounterHistogram {
    pub fn record(&mut self, value: u64) {
        self.count = self.count.saturating_add(1);
        self.sum = self.sum.saturating_add(value);
        self.max = self.max.max(value);
        let bucket = if value <= 1 {
            0
        } else {
            (u64::BITS - value.leading_zeros() - 1) as usize
        }
        .min(HISTOGRAM_BUCKETS - 1);
        self.histogram[bucket] = self.histogram[bucket].saturating_add(1);
    }

    pub fn merge(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        self.sum = self.sum.saturating_add(other.sum);
        self.max = self.max.max(other.max);
        for (total, value) in self.histogram.iter_mut().zip(other.histogram) {
            *total = total.saturating_add(value);
        }
    }
}

/// Strict bounded snapshot of observed profiling values. Optional values are
/// omitted from JSON when not measured; no defaults imply a measurement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineProfileV1 {
    pub schema_version: u8,
    pub sampled_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageCountersV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resident_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ring_capacity_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageCountersV1 {
    pub count: u64,
    pub sum_ns: u64,
    pub max_ns: u64,
    pub histogram: [u32; HISTOGRAM_BUCKETS],
}

impl PipelineProfileV1 {
    pub const MAX_STAMP_BYTES: usize = 32;
    pub const MAX_COUNT: u64 = 1_000_000_000_000;
    pub const MAX_DURATION_NS: u64 = 60_000_000_000;
    pub const MAX_BYTES: u64 = 1_u64 << 50;

    /// Return no snapshot if any supplied measurement violates its bound.
    /// `None` represents unavailable data and remains absent in serialized JSON.
    pub fn new(
        sampled_at: String,
        stage: Option<CounterHistogram>,
        resident_bytes: Option<u64>,
        ring_capacity_bytes: Option<u64>,
    ) -> Option<Self> {
        if sampled_at.is_empty() || sampled_at.len() > Self::MAX_STAMP_BYTES {
            return None;
        }
        if resident_bytes.is_some_and(|value| value > Self::MAX_BYTES)
            || ring_capacity_bytes.is_some_and(|value| value > Self::MAX_BYTES)
        {
            return None;
        }
        let stage = match stage {
            Some(value) => {
                if value.count > Self::MAX_COUNT
                    || value.sum > value.count.saturating_mul(Self::MAX_DURATION_NS)
                    || value.max > Self::MAX_DURATION_NS
                    || (value.count == 0 && (value.sum != 0 || value.max != 0))
                    || (value.count != 0 && value.max > value.sum)
                    || value.histogram.iter().map(|&v| u64::from(v)).sum::<u64>() != value.count
                {
                    return None;
                }
                Some(StageCountersV1 {
                    count: value.count,
                    sum_ns: value.sum,
                    max_ns: value.max,
                    histogram: value.histogram,
                })
            }
            None => None,
        };
        Some(Self {
            schema_version: 1,
            sampled_at,
            stage,
            resident_bytes,
            ring_capacity_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_tracks_bounded_logarithmic_buckets_and_merges() {
        let mut counters = CounterHistogram::default();
        for value in [0, 1, 2, 3, 4, u64::MAX] {
            counters.record(value);
        }
        assert_eq!(counters.count, 6);
        assert_eq!(counters.max, u64::MAX);
        assert_eq!(counters.histogram[0], 2);
        assert_eq!(counters.histogram[1], 2);
        assert_eq!(counters.histogram[2], 1);
        assert_eq!(counters.histogram[15], 1);

        let mut merged = CounterHistogram::default();
        merged.merge(&counters);
        merged.merge(&counters);
        assert_eq!(merged.count, 12);
        assert_eq!(merged.sum, counters.sum.saturating_mul(2));
    }

    #[test]
    fn snapshot_golden_omits_unavailable_measurements() {
        let mut counters = CounterHistogram::default();
        counters.record(0);
        counters.record(1_000);
        let snapshot = PipelineProfileV1::new("2026-12-09T07:58:00Z".into(), Some(counters), None, Some(4096)).unwrap();
        assert_eq!(
            serde_json::to_string(&snapshot).unwrap(),
            r#"{"schema_version":1,"sampled_at":"2026-12-09T07:58:00Z","stage":{"count":2,"sum_ns":1000,"max_ns":1000,"histogram":[1,0,0,0,0,0,0,0,0,1,0,0,0,0,0,0]},"ring_capacity_bytes":4096}"#
        );
    }

    #[test]
    fn malformed_or_overlarge_measurements_are_rejected() {
        assert!(PipelineProfileV1::new(String::new(), None, None, None).is_none());
        assert!(PipelineProfileV1::new("x".repeat(33), None, None, None).is_none());
        assert!(PipelineProfileV1::new("x".into(), None, Some(PipelineProfileV1::MAX_BYTES + 1), None).is_none());

        let mut mismatched = CounterHistogram::default();
        mismatched.count = 1;
        assert!(PipelineProfileV1::new("x".into(), Some(mismatched), None, None).is_none());

        let mut too_long = CounterHistogram::default();
        too_long.record(PipelineProfileV1::MAX_DURATION_NS + 1);
        assert!(PipelineProfileV1::new("x".into(), Some(too_long), None, None).is_none());
    }

    #[test]
    fn stage_counters_enforce_zero_count_and_maximum_consistency() {
        let mut zero_sum = CounterHistogram::default();
        zero_sum.max = 1;
        assert!(PipelineProfileV1::new("x".into(), Some(zero_sum), None, None).is_none());

        let mut zero_max = CounterHistogram::default();
        zero_max.sum = 1;
        assert!(PipelineProfileV1::new("x".into(), Some(zero_max), None, None).is_none());

        let mut max_exceeds_sum = CounterHistogram::default();
        max_exceeds_sum.count = 1;
        max_exceeds_sum.sum = 4;
        max_exceeds_sum.max = 5;
        max_exceeds_sum.histogram[2] = 1;
        assert!(PipelineProfileV1::new("x".into(), Some(max_exceeds_sum), None, None).is_none());

        let mut valid_empty = CounterHistogram::default();
        assert!(PipelineProfileV1::new("x".into(), Some(valid_empty), None, None).is_some());
        valid_empty.record(5);
        assert!(PipelineProfileV1::new("x".into(), Some(valid_empty), None, None).is_some());
    }

    #[test]
    fn stage_sum_is_bounded_by_count_times_maximum_duration() {
        let mut at_limit = CounterHistogram::default();
        at_limit.count = 2;
        at_limit.sum = 2 * PipelineProfileV1::MAX_DURATION_NS;
        at_limit.max = PipelineProfileV1::MAX_DURATION_NS;
        at_limit.histogram[15] = 2;
        assert!(PipelineProfileV1::new("x".into(), Some(at_limit), None, None).is_some());

        at_limit.sum += 1;
        assert!(PipelineProfileV1::new("x".into(), Some(at_limit), None, None).is_none());
    }

    #[test]
    fn stage_sum_at_saturated_u64_max_bound_is_accepted() {
        // A large count makes count * MAX_DURATION_NS saturate to u64::MAX, so a
        // u64::MAX sum is exactly at the saturated bound and must be accepted.
        // Keep the histogram total equal to count so this reaches the bound check.
        let mut saturated_bound = CounterHistogram::default();
        saturated_bound.count = 1_000_000_000;
        saturated_bound.sum = u64::MAX;
        saturated_bound.max = PipelineProfileV1::MAX_DURATION_NS;
        saturated_bound.histogram[15] = 1_000_000_000;
        assert_eq!(
            saturated_bound.count.saturating_mul(PipelineProfileV1::MAX_DURATION_NS),
            u64::MAX
        );
        assert!(PipelineProfileV1::new("x".into(), Some(saturated_bound), None, None).is_some());
    }
}
