//! Bounded wait for an IDR when switching the forwarded video stream.
//!
//! Switching between the dashboard, split-screen and passthrough streams must
//! start on an IDR, or the decoder renders P-frames against the wrong
//! reference. [`IdrGate`] drops frames until the new stream's IDR arrives, asks
//! for a keyframe at most twice per switch, and gives up after a hard timeout.
//!
//! The gate does no I/O, reads no clock and never blocks. The caller passes
//! `now` in and carries out the returned [`IdrAction`]. A stalled source sends
//! no frames, so the caller must also call [`IdrGate::poll`] by
//! [`IdrGate::next_deadline`]; otherwise nothing drives the timeout.
//!
//! The live proxy uses it for iPhone main-screen passthrough (`OverlayManager`)
//! and the alt screen (`AltScreenManager`).

use std::time::{Duration, Instant};

/// Retry and hard timeout for one switch, measured from [`IdrGate::begin_switch`].
///
/// `0 < retry_after < hard_timeout <= MAX_HARD_TIMEOUT` always holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdrTimeouts {
    retry_after: Duration,
    hard_timeout: Duration,
}

impl IdrTimeouts {
    pub const DEFAULT_RETRY_AFTER: Duration = Duration::from_millis(750);
    pub const DEFAULT_HARD_TIMEOUT: Duration = Duration::from_millis(2000);
    pub const MAX_HARD_TIMEOUT: Duration = Duration::from_secs(5);

    pub fn new(retry_after: Duration, hard_timeout: Duration) -> Result<Self, InvalidIdrTimeouts> {
        if retry_after.is_zero() || retry_after >= hard_timeout || hard_timeout > Self::MAX_HARD_TIMEOUT {
            return Err(InvalidIdrTimeouts { retry_after, hard_timeout });
        }
        Ok(Self { retry_after, hard_timeout })
    }

    pub fn retry_after(&self) -> Duration {
        self.retry_after
    }

    pub fn hard_timeout(&self) -> Duration {
        self.hard_timeout
    }
}

impl Default for IdrTimeouts {
    fn default() -> Self {
        Self {
            retry_after: Self::DEFAULT_RETRY_AFTER,
            hard_timeout: Self::DEFAULT_HARD_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid IDR timeouts: need 0 < retry_after ({retry_after:?}) < hard_timeout ({hard_timeout:?}) <= {max:?}",
    max = IdrTimeouts::MAX_HARD_TIMEOUT
)]
pub struct InvalidIdrTimeouts {
    pub retry_after: Duration,
    pub hard_timeout: Duration,
}

/// Why the gate gave up on a switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    /// No matching IDR arrived before the hard timeout.
    IdrTimeout {
        generation: u64,
        /// Time from the switch to the call that observed the timeout.
        waited: Duration,
        /// Whether the second keyframe request was sent.
        retried: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdrState {
    /// Frames of the current generation pass.
    Active,
    WaitingIdr {
        started_at: Instant,
        retried: bool,
        target_generation: u64,
    },
    /// Left only by [`IdrGate::begin_switch`] or [`IdrGate::cancel`]; a late IDR
    /// offered to [`IdrGate::on_frame`] does not recover.
    Fallback { reason: FallbackReason },
}

/// What the caller must do. Only [`IdrAction::PassFrame`] forwards the frame
/// that was offered; every other action means drop it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum IdrAction {
    PassFrame,
    DropUntilIdr,
    /// Ask the target stream for a keyframe.
    RequestKeyframe,
    /// Show the fallback output. [`IdrGate::on_frame`] repeats this for every
    /// frame while in [`IdrState::Fallback`], so handling it must be idempotent.
    Fallback {
        reason: FallbackReason,
    },
}

/// Saturating totals over the lifetime of one gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdrCounters {
    /// Every [`IdrAction::RequestKeyframe`] emitted, retries included.
    pub idr_requests: u64,
    pub idr_retries: u64,
    pub idr_timeouts: u64,
    pub idr_handoffs_ok: u64,
}

/// See the [module documentation](self).
#[derive(Debug)]
pub struct IdrGate {
    timeouts: IdrTimeouts,
    state: IdrState,
    generation: u64,
    counters: IdrCounters,
}

impl Default for IdrGate {
    fn default() -> Self {
        Self::new(IdrTimeouts::default())
    }
}

impl IdrGate {
    /// Starts [`IdrState::Active`] on generation 0.
    pub fn new(timeouts: IdrTimeouts) -> Self {
        Self {
            timeouts,
            state: IdrState::Active,
            generation: 0,
            counters: IdrCounters::default(),
        }
    }

    pub fn state(&self) -> IdrState {
        self.state
    }

    /// Generation of the latest switch.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn counters(&self) -> IdrCounters {
        self.counters
    }

    /// Switch to a new stream, cancelling any switch still waiting.
    ///
    /// Returns the generation the caller must attach to that stream's frames,
    /// and [`IdrAction::RequestKeyframe`]. Each call restarts the timeout, so
    /// switching again before it expires postpones the fallback.
    pub fn begin_switch(&mut self, now: Instant) -> (u64, IdrAction) {
        self.generation = self.generation.wrapping_add(1);
        self.state = IdrState::WaitingIdr {
            started_at: now,
            retried: false,
            target_generation: self.generation,
        };
        (self.generation, self.request_keyframe())
    }

    /// Stop waiting or leave fallback: the source is gone, or it delivered an
    /// IDR outside this gate. Counters and generation are unchanged.
    pub fn cancel(&mut self) {
        self.state = IdrState::Active;
    }

    /// Decide what to do with one frame of stream `generation`.
    ///
    /// Frames from other generations are never forwarded and never complete a
    /// switch. An expired timeout wins over an IDR that arrives with it.
    pub fn on_frame(&mut self, generation: u64, is_idr: bool, now: Instant) -> IdrAction {
        if let IdrState::Fallback { reason } = self.state {
            return IdrAction::Fallback { reason };
        }
        if let IdrState::WaitingIdr {
            started_at,
            target_generation,
            ..
        } = self.state
        {
            let expired = now.saturating_duration_since(started_at) >= self.timeouts.hard_timeout;
            if is_idr && generation == target_generation && !expired {
                self.state = IdrState::Active;
                self.counters.idr_handoffs_ok = self.counters.idr_handoffs_ok.saturating_add(1);
                return IdrAction::PassFrame;
            }
            return self.poll(now).unwrap_or(IdrAction::DropUntilIdr);
        }
        if generation == self.generation {
            IdrAction::PassFrame
        } else {
            IdrAction::DropUntilIdr
        }
    }

    /// Apply any due deadline. Returns [`IdrAction::RequestKeyframe`] for the
    /// single retry, [`IdrAction::Fallback`] once on timeout, otherwise `None`.
    pub fn poll(&mut self, now: Instant) -> Option<IdrAction> {
        let IdrState::WaitingIdr {
            started_at,
            retried,
            target_generation,
        } = self.state
        else {
            return None;
        };
        let waited = now.saturating_duration_since(started_at);
        if waited >= self.timeouts.hard_timeout {
            let reason = FallbackReason::IdrTimeout {
                generation: target_generation,
                waited,
                retried,
            };
            self.state = IdrState::Fallback { reason };
            self.counters.idr_timeouts = self.counters.idr_timeouts.saturating_add(1);
            return Some(IdrAction::Fallback { reason });
        }
        if !retried && waited >= self.timeouts.retry_after {
            self.state = IdrState::WaitingIdr {
                started_at,
                retried: true,
                target_generation,
            };
            self.counters.idr_retries = self.counters.idr_retries.saturating_add(1);
            return Some(self.request_keyframe());
        }
        None
    }

    /// When [`Self::poll`] next has work, or `None` if no switch is waiting.
    pub fn next_deadline(&self) -> Option<Instant> {
        let IdrState::WaitingIdr { started_at, retried, .. } = self.state else {
            return None;
        };
        let after = if retried {
            self.timeouts.hard_timeout
        } else {
            self.timeouts.retry_after
        };
        // `after` is at most MAX_HARD_TIMEOUT; an unrepresentable deadline is due now.
        Some(started_at.checked_add(after).unwrap_or(started_at))
    }

    fn request_keyframe(&mut self) -> IdrAction {
        self.counters.idr_requests = self.counters.idr_requests.saturating_add(1);
        IdrAction::RequestKeyframe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETRY: Duration = IdrTimeouts::DEFAULT_RETRY_AFTER;
    const HARD: Duration = IdrTimeouts::DEFAULT_HARD_TIMEOUT;
    const TICK: Duration = Duration::from_millis(1);

    fn waiting() -> (IdrGate, u64, Instant) {
        let mut gate = IdrGate::default();
        let start = Instant::now();
        let (generation, action) = gate.begin_switch(start);
        assert_eq!(action, IdrAction::RequestKeyframe);
        (gate, generation, start)
    }

    fn counters(requests: u64, retries: u64, timeouts: u64, ok: u64) -> IdrCounters {
        IdrCounters {
            idr_requests: requests,
            idr_retries: retries,
            idr_timeouts: timeouts,
            idr_handoffs_ok: ok,
        }
    }

    fn timeout(generation: u64, waited: Duration, retried: bool) -> FallbackReason {
        FallbackReason::IdrTimeout {
            generation,
            waited,
            retried,
        }
    }

    #[test]
    fn timeouts_are_bounded_and_ordered() {
        let ms = Duration::from_millis;
        let defaults = IdrTimeouts::default();
        assert_eq!(IdrTimeouts::new(RETRY, HARD), Ok(defaults));
        assert_eq!((defaults.retry_after(), defaults.hard_timeout()), (ms(750), ms(2000)));
        assert!(IdrTimeouts::new(ms(1), IdrTimeouts::MAX_HARD_TIMEOUT).is_ok());
        for (retry, hard) in [
            (Duration::ZERO, HARD),
            (HARD, HARD),
            (HARD, RETRY),
            (RETRY, IdrTimeouts::MAX_HARD_TIMEOUT + TICK),
            (RETRY, Duration::MAX),
        ] {
            assert!(IdrTimeouts::new(retry, hard).is_err(), "{retry:?} {hard:?}");
        }
    }

    #[test]
    fn a_new_gate_passes_generation_zero_without_timers() {
        let mut gate = IdrGate::default();
        let now = Instant::now();
        assert_eq!(gate.on_frame(0, false, now), IdrAction::PassFrame);
        assert_eq!(gate.on_frame(1, true, now), IdrAction::DropUntilIdr);
        assert_eq!(gate.poll(now + HARD), None);
        assert_eq!(gate.next_deadline(), None);
        assert_eq!(gate.counters(), IdrCounters::default());
    }

    #[test]
    fn immediate_idr_hands_off_cleanly() {
        let (mut gate, generation, start) = waiting();
        assert_eq!(gate.on_frame(generation, true, start), IdrAction::PassFrame);
        assert_eq!(gate.state(), IdrState::Active);
        assert_eq!(gate.on_frame(generation, false, start + HARD), IdrAction::PassFrame);
        assert_eq!(gate.on_frame(generation - 1, true, start), IdrAction::DropUntilIdr);
        assert_eq!(gate.poll(start + HARD), None);
        assert_eq!(gate.next_deadline(), None);
        assert_eq!(gate.counters(), counters(1, 0, 0, 1));
    }

    #[test]
    fn p_frames_are_dropped_while_waiting() {
        let (mut gate, generation, start) = waiting();
        for ms in [0, 33, 66, 749] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(gate.on_frame(generation, false, now), IdrAction::DropUntilIdr);
        }
        assert_eq!(gate.counters(), counters(1, 0, 0, 0));
    }

    #[test]
    fn retries_exactly_once_at_the_retry_deadline() {
        let (mut gate, generation, start) = waiting();
        assert_eq!(gate.next_deadline(), Some(start + RETRY));
        assert_eq!(gate.poll(start + RETRY - TICK), None);
        assert_eq!(gate.poll(start + RETRY), Some(IdrAction::RequestKeyframe));
        assert_eq!(gate.next_deadline(), Some(start + HARD));
        assert_eq!(gate.poll(start + RETRY), None);
        assert_eq!(gate.on_frame(generation, false, start + HARD - TICK), IdrAction::DropUntilIdr);
        assert_eq!(gate.counters(), counters(2, 1, 0, 0));
        // An IDR just before the hard deadline still completes the switch.
        assert_eq!(gate.on_frame(generation, true, start + HARD - TICK), IdrAction::PassFrame);
        assert_eq!(gate.counters(), counters(2, 1, 0, 1));
    }

    #[test]
    fn a_frame_can_trigger_the_retry() {
        let (mut gate, generation, start) = waiting();
        assert_eq!(gate.on_frame(generation, false, start + RETRY), IdrAction::RequestKeyframe);
        assert_eq!(gate.on_frame(generation, false, start + RETRY), IdrAction::DropUntilIdr);
        assert_eq!(gate.counters(), counters(2, 1, 0, 0));
    }

    #[test]
    fn hard_timeout_falls_back_once_and_stays_there() {
        let (mut gate, generation, start) = waiting();
        assert_eq!(gate.poll(start + RETRY), Some(IdrAction::RequestKeyframe));
        let reason = timeout(generation, HARD, true);
        assert_eq!(gate.poll(start + HARD), Some(IdrAction::Fallback { reason }));
        assert_eq!(gate.state(), IdrState::Fallback { reason });
        assert_eq!(gate.poll(start + HARD * 2), None);
        assert_eq!(gate.next_deadline(), None);
        // A late IDR does not recover, and the fallback is counted once.
        for _ in 0..2 {
            assert_eq!(gate.on_frame(generation, true, start + HARD * 2), IdrAction::Fallback { reason });
        }
        assert_eq!(gate.counters(), counters(2, 1, 1, 0));
    }

    #[test]
    fn expired_timeout_wins_over_idr_and_skips_a_missed_retry() {
        let (mut gate, generation, start) = waiting();
        let reason = timeout(generation, HARD, false);
        assert_eq!(gate.on_frame(generation, true, start + HARD), IdrAction::Fallback { reason });
        assert_eq!(gate.counters(), counters(1, 0, 1, 0));
    }

    #[test]
    fn wrong_generation_idr_is_ignored() {
        let (mut gate, generation, start) = waiting();
        for other in [generation - 1, generation + 1] {
            assert_eq!(gate.on_frame(other, true, start), IdrAction::DropUntilIdr);
        }
        assert!(matches!(gate.state(), IdrState::WaitingIdr { target_generation, .. } if target_generation == generation));
        // Stale frames still drive the deadlines.
        assert_eq!(gate.on_frame(generation - 1, true, start + RETRY), IdrAction::RequestKeyframe);
        let reason = timeout(generation, HARD, true);
        assert_eq!(gate.on_frame(generation - 1, true, start + HARD), IdrAction::Fallback { reason });
        assert_eq!(gate.counters(), counters(2, 1, 1, 0));
    }

    #[test]
    fn repeated_switches_cancel_the_previous_wait() {
        let (mut gate, first, start) = waiting();
        assert_eq!(gate.poll(start + RETRY), Some(IdrAction::RequestKeyframe));
        let second_start = start + HARD - TICK;
        let (second, _) = gate.begin_switch(second_start);
        let (third, _) = gate.begin_switch(second_start);
        assert!(first < second && second < third);
        assert_eq!(
            gate.state(),
            IdrState::WaitingIdr {
                started_at: second_start,
                retried: false,
                target_generation: third,
            }
        );
        // The cancelled switches' deadlines and IDRs no longer apply.
        assert_eq!(gate.poll(start + HARD), None);
        for stale in [first, second] {
            assert_eq!(gate.on_frame(stale, true, start + HARD), IdrAction::DropUntilIdr);
        }
        assert_eq!(gate.on_frame(third, true, start + HARD), IdrAction::PassFrame);
        assert_eq!(gate.counters(), counters(4, 1, 0, 1));
    }

    #[test]
    fn switching_leaves_fallback_and_counters_accumulate() {
        let (mut gate, _, start) = waiting();
        assert!(matches!(gate.poll(start + HARD), Some(IdrAction::Fallback { .. })));
        let restart = start + HARD;
        let (generation, action) = gate.begin_switch(restart);
        assert_eq!(action, IdrAction::RequestKeyframe);
        assert_eq!(gate.poll(restart + RETRY), Some(IdrAction::RequestKeyframe));
        assert_eq!(gate.on_frame(generation, true, restart + RETRY), IdrAction::PassFrame);
        assert_eq!(gate.counters(), counters(3, 1, 1, 1));
    }

    #[test]
    fn cancel_stops_a_wait_and_leaves_fallback() {
        let (mut gate, generation, start) = waiting();
        gate.cancel();
        assert_eq!(gate.next_deadline(), None);
        assert_eq!(gate.poll(start + HARD), None);
        assert_eq!(gate.counters(), counters(1, 0, 0, 0));
        let (next, _) = gate.begin_switch(start);
        assert!(next > generation);
        assert!(matches!(gate.poll(start + HARD), Some(IdrAction::Fallback { .. })));
        gate.cancel();
        assert_eq!(gate.state(), IdrState::Active);
        assert_eq!(gate.on_frame(next, false, start + HARD), IdrAction::PassFrame);
    }

    #[test]
    fn a_clock_reading_before_the_switch_counts_as_no_time_elapsed() {
        let base = Instant::now();
        let mut gate = IdrGate::default();
        let (generation, _) = gate.begin_switch(base + HARD);
        assert_eq!(gate.on_frame(generation, false, base), IdrAction::DropUntilIdr);
        assert_eq!(gate.counters(), counters(1, 0, 0, 0));
    }
}
