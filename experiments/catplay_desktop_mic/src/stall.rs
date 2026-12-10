//! Pure device-stall gap arithmetic for microphone capture.
//!
//! The CPAL callback path measures wall time between callbacks and turns a
//! late interval into a bounded PCM timeline gap. This module keeps that
//! arithmetic free of devices and clocks (callers pass [`Instant`]s) so the
//! start/pause/resume/stop handshake and the bounds can be tested offline.

#![cfg_attr(not(any(test, feature = "cpal-capture")), allow(dead_code))]

use std::time::{Duration, Instant};

/// Minimum slack before a late callback is treated as a device stall.
///
/// A callback is late only when the wall time since the previous callback
/// ended exceeds the audio duration that callback produced by more than
/// `max(50ms, produced/2)`. The floor absorbs normal scheduler jitter for
/// short callbacks; the half-duration term scales the allowance to large
/// device periods.
const STALL_TOLERANCE_FLOOR: Duration = Duration::from_millis(50);

/// Per-callback cap for recorded stall gaps: one second of negotiated output.
///
/// Longer stalls are intentionally truncated rather than carried as debt. A
/// multi-second backlog of silence would keep draining for just as long,
/// delaying live PCM behind stale silence and growing end-to-end latency
/// without bound. Within the cap, a gap that does not fit in the ring is
/// carried by `CaptureHandoff` and published before later PCM, so no unread
/// PCM is overwritten and gap-before-PCM ordering is preserved.
const MAX_GAP_SECONDS: u64 = 1;

/// Number of frame-aligned output samples missing between two callbacks.
///
/// `elapsed` is the wall time since the previous callback ended and
/// `prev_output_samples` is what that callback produced. Returns `0` while
/// within tolerance. Once the tolerance is exceeded the whole shortfall
/// (`elapsed - previous duration`) is recorded, capped at one second of
/// output: the tolerance is a detection threshold, not a discount.
pub(crate) fn stall_gap_samples(elapsed: Duration, prev_output_samples: usize, out_sample_rate: u32, out_channels: usize) -> usize {
    let channels = out_channels.max(1);
    let samples_per_second = (out_sample_rate.max(1) as u64).saturating_mul(channels as u64);

    let prev_ns = (prev_output_samples as u64).saturating_mul(1_000_000_000) / samples_per_second;
    let prev_duration = Duration::from_nanos(prev_ns);
    let tolerance = STALL_TOLERANCE_FLOOR.max(prev_duration / 2);
    if elapsed <= prev_duration + tolerance {
        return 0;
    }

    let missing = elapsed.saturating_sub(prev_duration);
    let missing_samples = missing
        .as_nanos()
        .saturating_mul(samples_per_second as u128)
        / 1_000_000_000u128;
    let cap = samples_per_second.saturating_mul(MAX_GAP_SECONDS).min(usize::MAX as u64);
    let bounded = missing_samples.min(cap as u128) as usize;
    bounded / channels * channels
}

/// Per-stream stall baseline used by the capture callback.
///
/// An epoch change (start/pause/resume/stop) discards the baseline so a pause
/// interval is never mistaken for a device stall; the first callback of a new
/// epoch establishes a fresh baseline.
pub(crate) struct StallTracker {
    out_sample_rate: u32,
    out_channels: usize,
    last_epoch: u64,
    last_end: Option<Instant>,
    last_output_samples: usize,
}

impl StallTracker {
    pub(crate) fn new(epoch: u64, out_sample_rate: u32, out_channels: usize) -> Self {
        Self {
            out_sample_rate,
            out_channels,
            last_epoch: epoch,
            last_end: None,
            last_output_samples: 0,
        }
    }

    /// Observe the start of a callback. Returns the bounded, frame-aligned gap
    /// to publish before this callback's PCM.
    pub(crate) fn begin(&mut self, epoch: u64, now: Instant) -> usize {
        if epoch != self.last_epoch {
            self.last_epoch = epoch;
            self.last_end = None;
            self.last_output_samples = 0;
        }
        self.last_end.map_or(0, |prev_end| {
            stall_gap_samples(
                now.saturating_duration_since(prev_end),
                self.last_output_samples,
                self.out_sample_rate,
                self.out_channels,
            )
        })
    }

    /// Record the callback end and the output samples it produced.
    pub(crate) fn end(&mut self, now: Instant, output_samples: usize) {
        self.last_end = Some(now);
        self.last_output_samples = output_samples;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const CHANNELS: usize = 2;
    /// Samples in one millisecond of stereo output at 48 kHz.
    const SAMPLES_PER_MS: usize = 48 * CHANNELS;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn tolerance_floor_absorbs_short_callback_jitter() {
        // The previous callback produced 10ms of audio.
        let prev = 10 * SAMPLES_PER_MS;
        assert_eq!(
            stall_gap_samples(ms(60), prev, RATE, CHANNELS),
            0,
            "exactly at the tolerance boundary is not a stall"
        );
        // Past the boundary the whole shortfall is recorded, not just the
        // excess over the tolerance.
        assert_eq!(stall_gap_samples(ms(61), prev, RATE, CHANNELS), 51 * SAMPLES_PER_MS);
    }

    #[test]
    fn tolerance_is_half_of_large_callback_duration() {
        let prev = 200 * SAMPLES_PER_MS;
        assert_eq!(stall_gap_samples(ms(300), prev, RATE, CHANNELS), 0);
        assert_eq!(stall_gap_samples(ms(301), prev, RATE, CHANNELS), 101 * SAMPLES_PER_MS);
    }

    #[test]
    fn gap_is_capped_at_one_second_of_negotiated_output() {
        let prev = 10 * SAMPLES_PER_MS;
        assert_eq!(
            stall_gap_samples(Duration::from_secs(10), prev, RATE, CHANNELS),
            RATE as usize * CHANNELS
        );
        assert_eq!(stall_gap_samples(Duration::from_secs(10), prev, 16_000, 1), 16_000);
        assert_eq!(stall_gap_samples(Duration::from_secs(10), prev, 8_000, 1), 8_000);
    }

    #[test]
    fn gap_is_frame_aligned() {
        // Three channels make frame alignment observable in the sample count.
        let channels = 3;
        let prev = 10 * 48 * channels;
        let gap = stall_gap_samples(Duration::from_micros(60_501), prev, RATE, channels);
        assert_eq!(gap, 7272);
        assert_eq!(gap % channels, 0);
    }

    #[test]
    fn epoch_change_discards_pause_interval() {
        let base = Instant::now();
        let mut tracker = StallTracker::new(0, RATE, CHANNELS);
        assert_eq!(tracker.begin(0, base), 0);
        tracker.end(base + ms(10), 10 * SAMPLES_PER_MS);

        // A normal callback is not a stall.
        assert_eq!(tracker.begin(0, base + ms(20)), 0);
        tracker.end(base + ms(30), 10 * SAMPLES_PER_MS);

        // Pause for five seconds, then resume bumps the epoch. The first
        // callback after resume must not count the pause as a device stall.
        assert_eq!(tracker.begin(1, base + ms(5_030)), 0);
        tracker.end(base + ms(5_040), 10 * SAMPLES_PER_MS);
        assert_eq!(tracker.begin(1, base + ms(5_050)), 0);

        // Without the epoch change the same interval is a capped gap.
        let mut stale = StallTracker::new(0, RATE, CHANNELS);
        assert_eq!(stale.begin(0, base), 0);
        stale.end(base + ms(10), 10 * SAMPLES_PER_MS);
        assert_eq!(stale.begin(0, base + ms(5_020)), RATE as usize * CHANNELS);
    }
}
