//! Experimental idle-gap opportunistic overlay / snapshot scheduler.
//!
//! CarPlay screens often go static and the iPhone stops sending video frames
//! for hundreds of milliseconds or longer. That quiet gap is headroom for a
//! lightweight opportunistic action: capture a backdrop from an IDR frame,
//! encode a blurred/dimmed overlay update, or emit a `P_Skip` refresh. The
//! moment a real phone frame arrives, any quiet-gap work yields.
//!
//! This module is deliberately **default off** and opt-in only when
//! `CATPLAY_IDLE_GAP_OVERLAY=1`. It is a pure, deterministic state machine
//! with no I/O, no clock reads, no background tasks and no live passthrough
//! wiring yet. The caller supplies `now` and carries out the returned
//! [`IdleGapAction`]. It is ready to sit at the `VideoDecoder`/`VideoEncoder`
//! seam without 64-bit atomics, so it remains safe on 32-bit MIPS.
//!
//! State machine:
//! - [`IdleGapScheduler::on_phone_frame`] always yields, records the frame
//!   timestamp and remembers an available IDR. If a quiet gap was active, it
//!   cancels it and counts a preemption.
//! - [`IdleGapScheduler::poll`] only acts once at least `quiet_threshold` has
//!   elapsed since the last phone frame. Entering that gap is counted once;
//!   actions are limited by `min_overlay_interval` and `max_gap_actions`.
//!   Priority is snapshot (if an IDR is available), overlay encode (if dirty),
//!   then `P_Skip`.
//! - A preemption latches one [`IdleGapAction::Yield`] for the next poll while
//!   the phone stream is active, so a caller that only observes `poll` still
//!   learns to abandon gap work. The latch expires once a new quiet gap is
//!   eligible.
//!
//! [`IdleGapStats`] contains only privacy-safe counters suitable for
//! diagnostics serialization.

use std::ffi::OsStr;
use std::time::{Duration, Instant};

use serde::Serialize;

/// Environment flag enabling the scheduler. Exactly `"1"` opts in.
pub const ENV_VAR: &str = "CATPLAY_IDLE_GAP_OVERLAY";
/// Default time without a phone frame before a quiet gap begins.
pub const DEFAULT_QUIET_THRESHOLD: Duration = Duration::from_millis(250);
/// Default minimum time between opportunistic actions.
pub const DEFAULT_MIN_OVERLAY_INTERVAL: Duration = Duration::from_millis(500);
/// Default cap on actions performed during one quiet gap.
pub const DEFAULT_MAX_GAP_ACTIONS: u32 = 4;

/// Configuration for [`IdleGapScheduler`].
///
/// The scheduler is disabled by default; [`IdleGapConfig::from_env`] enables
/// it only when `CATPLAY_IDLE_GAP_OVERLAY` is exactly `"1"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleGapConfig {
    pub enabled: bool,
    /// Time since the last phone frame before entering a quiet gap.
    pub quiet_threshold: Duration,
    /// Minimum time between opportunistic actions, across gaps as well as
    /// within one gap.
    pub min_overlay_interval: Duration,
    /// Maximum actions performed during one quiet gap. Zero disables actions
    /// while still allowing gaps to be observed.
    pub max_gap_actions: u32,
}

impl Default for IdleGapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            quiet_threshold: DEFAULT_QUIET_THRESHOLD,
            min_overlay_interval: DEFAULT_MIN_OVERLAY_INTERVAL,
            max_gap_actions: DEFAULT_MAX_GAP_ACTIONS,
        }
    }
}

impl IdleGapConfig {
    /// Read the opt-in flag from the process environment; all other values
    /// (including unset) keep the scheduler disabled.
    pub fn from_env() -> Self {
        Self::from_env_value(std::env::var_os(ENV_VAR).as_deref())
    }

    /// Pure flag parser, separated so tests never mutate process environment.
    fn from_env_value(flag: Option<&OsStr>) -> Self {
        Self {
            enabled: flag.is_some_and(|value| value == "1"),
            ..Self::default()
        }
    }
}

/// Action requested from the video/overlay loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum IdleGapAction {
    /// Nothing to do right now.
    None,
    /// Capture an opportunistic backdrop snapshot from the last decoded IDR.
    TakeSnapshot,
    /// Encode an opportunistic overlay update (`overlay_dirty` was true).
    EncodeOverlay,
    /// Emit a `P_Skip` refresh while no snapshot or overlay work is pending.
    EmitPSkip,
    /// Abandon quiet-gap work and yield to the phone video path.
    Yield,
}

/// Privacy-safe lifetime counters for [`IdleGapScheduler`].
///
/// Only aggregate counts are exposed: no timestamps, frame contents, device
/// identifiers or other PII.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct IdleGapStats {
    /// Transitions from active streaming into a quiet gap.
    pub gaps_entered: u64,
    /// [`IdleGapAction::TakeSnapshot`] actions emitted.
    pub snapshots_triggered: u64,
    /// [`IdleGapAction::EncodeOverlay`] actions emitted.
    pub overlays_encoded: u64,
    /// [`IdleGapAction::EmitPSkip`] actions emitted.
    pub pskips_emitted: u64,
    /// Phone frames that arrived while a quiet gap was active and cancelled it.
    pub preemptions: u64,
    /// Polls with pending overlay work while the phone stream was busy.
    pub dropped_when_busy: u64,
}

/// Deterministic idle-gap scheduler. See the [module documentation](self).
#[derive(Debug)]
pub struct IdleGapScheduler {
    config: IdleGapConfig,
    last_phone_frame: Option<Instant>,
    last_action_at: Option<Instant>,
    idr_available: bool,
    in_gap: bool,
    gap_actions: u32,
    yield_pending: bool,
    stats: IdleGapStats,
}

impl Default for IdleGapScheduler {
    fn default() -> Self {
        Self::new(IdleGapConfig::default())
    }
}

impl IdleGapScheduler {
    pub fn new(config: IdleGapConfig) -> Self {
        Self {
            config,
            last_phone_frame: None,
            last_action_at: None,
            idr_available: false,
            in_gap: false,
            gap_actions: 0,
            yield_pending: false,
            stats: IdleGapStats::default(),
        }
    }

    pub fn config(&self) -> IdleGapConfig {
        self.config
    }

    pub fn stats(&self) -> IdleGapStats {
        self.stats
    }

    /// Whether the scheduler currently considers the phone stream quiet.
    pub fn in_quiet_gap(&self) -> bool {
        self.in_gap
    }

    /// Whether a decoded IDR is available for the next snapshot.
    pub fn idr_available(&self) -> bool {
        self.idr_available
    }

    /// Observe a real phone video frame.
    ///
    /// Always returns [`IdleGapAction::Yield`]: phone video takes priority
    /// over any opportunistic work. An active quiet gap is cancelled and
    /// counted as a preemption. An IDR marks snapshot availability until it
    /// is consumed by [`IdleGapAction::TakeSnapshot`].
    pub fn on_phone_frame(&mut self, now: Instant, is_idr: bool) -> IdleGapAction {
        if !self.config.enabled {
            return IdleGapAction::Yield;
        }
        if self.in_gap {
            self.stats.preemptions = self.stats.preemptions.saturating_add(1);
            self.yield_pending = true;
        }
        self.in_gap = false;
        self.gap_actions = 0;
        self.last_phone_frame = Some(now);
        if is_idr {
            self.idr_available = true;
        }
        IdleGapAction::Yield
    }

    /// Poll for the next opportunistic action.
    ///
    /// Returns [`IdleGapAction::None`] until `quiet_threshold` has elapsed
    /// since the last phone frame, while rate-limited by
    /// `min_overlay_interval`, or after `max_gap_actions` have been emitted in
    /// the current gap. While the stream is still active, a preempted gap
    /// surfaces one [`IdleGapAction::Yield`] first.
    pub fn poll(&mut self, now: Instant, overlay_dirty: bool) -> IdleGapAction {
        if !self.config.enabled {
            return IdleGapAction::None;
        }
        let Some(last_frame) = self.last_phone_frame else {
            return IdleGapAction::None;
        };
        let quiet_for = now.saturating_duration_since(last_frame);
        if quiet_for < self.config.quiet_threshold {
            self.in_gap = false;
            self.gap_actions = 0;
            if self.yield_pending {
                self.yield_pending = false;
                return IdleGapAction::Yield;
            }
            if overlay_dirty {
                self.stats.dropped_when_busy = self.stats.dropped_when_busy.saturating_add(1);
            }
            return IdleGapAction::None;
        }
        // A yield signal is only relevant while phone frames are still
        // flowing. Once a fresh quiet gap is eligible, it is stale.
        self.yield_pending = false;
        if !self.in_gap {
            self.in_gap = true;
            self.gap_actions = 0;
            self.stats.gaps_entered = self.stats.gaps_entered.saturating_add(1);
        }
        if self.gap_actions >= self.config.max_gap_actions {
            return IdleGapAction::None;
        }
        if let Some(last_action) = self.last_action_at {
            if now.saturating_duration_since(last_action) < self.config.min_overlay_interval {
                return IdleGapAction::None;
            }
        }

        let action = if self.idr_available {
            self.idr_available = false;
            self.stats.snapshots_triggered = self.stats.snapshots_triggered.saturating_add(1);
            IdleGapAction::TakeSnapshot
        } else if overlay_dirty {
            self.stats.overlays_encoded = self.stats.overlays_encoded.saturating_add(1);
            IdleGapAction::EncodeOverlay
        } else {
            self.stats.pskips_emitted = self.stats.pskips_emitted.saturating_add(1);
            IdleGapAction::EmitPSkip
        };
        self.gap_actions = self.gap_actions.saturating_add(1);
        self.last_action_at = Some(now);
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn enabled() -> IdleGapConfig {
        IdleGapConfig {
            enabled: true,
            ..IdleGapConfig::default()
        }
    }

    fn scheduler(config: IdleGapConfig) -> IdleGapScheduler {
        IdleGapScheduler::new(config)
    }

    #[test]
    fn defaults_are_off_with_documented_thresholds() {
        let config = IdleGapConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.quiet_threshold, ms(250));
        assert_eq!(config.min_overlay_interval, ms(500));
        assert_eq!(config.max_gap_actions, DEFAULT_MAX_GAP_ACTIONS);
        assert!(config.max_gap_actions > 0);
        assert_eq!(IdleGapScheduler::default().config(), config);
    }

    #[test]
    fn from_env_is_true_only_for_exact_one() {
        assert!(!IdleGapConfig::from_env_value(None).enabled);
        assert!(!IdleGapConfig::from_env_value(Some(OsStr::new("0"))).enabled);
        assert!(!IdleGapConfig::from_env_value(Some(OsStr::new("true"))).enabled);
        assert!(!IdleGapConfig::from_env_value(Some(OsStr::new(" 1"))).enabled);
        let enabled = IdleGapConfig::from_env_value(Some(OsStr::new("1")));
        assert!(enabled.enabled);
        assert_eq!(enabled.quiet_threshold, ms(250));
        assert_eq!(enabled.min_overlay_interval, ms(500));
        assert_eq!(enabled.max_gap_actions, DEFAULT_MAX_GAP_ACTIONS);
    }

    #[test]
    fn default_off_never_triggers_actions() {
        let mut scheduler = IdleGapScheduler::default();
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, true), IdleGapAction::Yield);
        for offset in [0, 250, 1000, 10_000] {
            assert_eq!(scheduler.poll(start + ms(offset), true), IdleGapAction::None);
        }
        let mut config = enabled();
        config.enabled = false;
        let mut explicit_off = IdleGapScheduler::new(config);
        assert_eq!(explicit_off.on_phone_frame(start, true), IdleGapAction::Yield);
        assert_eq!(explicit_off.poll(start + ms(250), true), IdleGapAction::None);
        assert_eq!(explicit_off.stats(), IdleGapStats::default());
        assert_eq!(scheduler.stats(), IdleGapStats::default());
        assert!(!scheduler.in_quiet_gap());
        assert!(!scheduler.idr_available());
    }

    #[test]
    fn active_phone_stream_never_triggers_actions() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        for frame in 0..10 {
            let now = start + ms(frame * 40);
            assert_eq!(scheduler.on_phone_frame(now, frame == 0), IdleGapAction::Yield);
            // Poll both just after the frame and near the threshold, but always
            // with the next phone frame arriving before 250 ms.
            for probe in [0, 100, 249] {
                assert_eq!(
                    scheduler.poll(now + ms(probe), true),
                    IdleGapAction::None,
                    "frame {frame} probe {probe}"
                );
            }
        }
        let stats = scheduler.stats();
        assert_eq!(stats.gaps_entered, 0);
        assert_eq!(stats.snapshots_triggered, 0);
        assert_eq!(stats.overlays_encoded, 0);
        assert_eq!(stats.pskips_emitted, 0);
        assert_eq!(stats.preemptions, 0);
        assert!(stats.dropped_when_busy > 0);
    }

    #[test]
    fn quiet_gap_takes_snapshot_when_idr_is_available() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, true), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(249), false), IdleGapAction::None);
        assert_eq!(scheduler.stats().gaps_entered, 0);
        assert_eq!(scheduler.poll(start + ms(250), false), IdleGapAction::TakeSnapshot);
        assert_eq!(scheduler.stats().gaps_entered, 1);
        assert_eq!(scheduler.stats().snapshots_triggered, 1);
        assert_eq!(scheduler.stats().overlays_encoded, 0);
        assert_eq!(scheduler.stats().pskips_emitted, 0);
        assert!(scheduler.in_quiet_gap());
        assert!(!scheduler.idr_available());
    }

    #[test]
    fn quiet_gap_encodes_overlay_when_dirty_without_idr() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), true), IdleGapAction::EncodeOverlay);
        let stats = scheduler.stats();
        assert_eq!(stats.gaps_entered, 1);
        assert_eq!(stats.overlays_encoded, 1);
        assert_eq!(stats.snapshots_triggered, 0);
        assert_eq!(stats.pskips_emitted, 0);
    }

    #[test]
    fn quiet_gap_emits_pskip_when_clean_without_idr() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), false), IdleGapAction::EmitPSkip);
        let stats = scheduler.stats();
        assert_eq!(stats.gaps_entered, 1);
        assert_eq!(stats.pskips_emitted, 1);
        assert_eq!(stats.snapshots_triggered, 0);
        assert_eq!(stats.overlays_encoded, 0);
    }

    #[test]
    fn snapshot_precedes_overlay_and_only_consumes_idr_once() {
        let mut config = enabled();
        config.max_gap_actions = 3;
        let mut scheduler = scheduler(config);
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, true), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), true), IdleGapAction::TakeSnapshot);
        assert_eq!(scheduler.poll(start + ms(250), true), IdleGapAction::None);
        assert_eq!(scheduler.poll(start + ms(750), true), IdleGapAction::EncodeOverlay);
        assert_eq!(scheduler.poll(start + ms(1250), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.poll(start + ms(2000), false), IdleGapAction::None);
        let stats = scheduler.stats();
        assert_eq!(stats.gaps_entered, 1);
        assert_eq!(stats.snapshots_triggered, 1);
        assert_eq!(stats.overlays_encoded, 1);
        assert_eq!(stats.pskips_emitted, 1);
    }

    #[test]
    fn phone_frame_mid_gap_yields_and_counts_preemption() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), false), IdleGapAction::EmitPSkip);
        assert!(scheduler.in_quiet_gap());

        let resume = start + ms(300);
        assert_eq!(scheduler.on_phone_frame(resume, false), IdleGapAction::Yield);
        assert_eq!(scheduler.stats().preemptions, 1);
        assert!(!scheduler.in_quiet_gap());
        // The preemption also surfaces through poll for poll-only callers.
        assert_eq!(scheduler.poll(resume, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(resume, false), IdleGapAction::None);

        // A later quiet gap works normally and rate limiting still holds.
        assert_eq!(scheduler.poll(resume + ms(250), false), IdleGapAction::None);
        assert_eq!(scheduler.poll(resume + ms(500), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.stats().gaps_entered, 2);
        assert_eq!(scheduler.stats().preemptions, 1);
        assert_eq!(scheduler.stats().pskips_emitted, 2);
    }

    #[test]
    fn phone_frames_while_streaming_do_not_count_preemptions() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        for frame in 0..4 {
            assert_eq!(scheduler.on_phone_frame(start + ms(frame * 33), true), IdleGapAction::Yield);
        }
        assert_eq!(scheduler.stats().preemptions, 0);
        assert_eq!(scheduler.stats().gaps_entered, 0);
    }

    #[test]
    fn min_overlay_interval_bounds_actions_within_a_gap() {
        let mut config = enabled();
        config.max_gap_actions = 10;
        let mut scheduler = scheduler(config);
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.poll(start + ms(749), false), IdleGapAction::None);
        assert_eq!(scheduler.poll(start + ms(750), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.poll(start + ms(1249), false), IdleGapAction::None);
        assert_eq!(scheduler.poll(start + ms(1250), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.stats().pskips_emitted, 3);
        assert_eq!(scheduler.stats().gaps_entered, 1);
    }

    #[test]
    fn max_gap_actions_caps_one_gap_and_resets_for_the_next() {
        let mut config = enabled();
        config.max_gap_actions = 2;
        let mut scheduler = scheduler(config);
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.poll(start + ms(750), false), IdleGapAction::EmitPSkip);
        // Cap reached: no more work in this long quiet gap.
        assert_eq!(scheduler.poll(start + ms(1250), false), IdleGapAction::None);
        assert_eq!(scheduler.poll(start + ms(10_000), false), IdleGapAction::None);
        assert_eq!(scheduler.stats().gaps_entered, 1);
        assert_eq!(scheduler.stats().pskips_emitted, 2);

        // A phone frame ends the gap; the next gap gets a fresh cap.
        let next = start + ms(10_001);
        assert_eq!(scheduler.on_phone_frame(next, false), IdleGapAction::Yield);
        assert_eq!(scheduler.stats().preemptions, 1);
        assert_eq!(scheduler.poll(next + ms(250), false), IdleGapAction::EmitPSkip);
        assert_eq!(scheduler.stats().gaps_entered, 2);
        assert_eq!(scheduler.stats().pskips_emitted, 3);
    }

    #[test]
    fn zero_max_gap_actions_observes_gap_but_never_acts() {
        let mut config = enabled();
        config.max_gap_actions = 0;
        let mut scheduler = scheduler(config);
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, false), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), true), IdleGapAction::None);
        assert_eq!(scheduler.stats().gaps_entered, 1);
        assert_eq!(scheduler.stats().overlays_encoded, 0);
    }

    #[test]
    fn new_idr_after_consumption_restores_snapshot_availability() {
        let mut scheduler = scheduler(enabled());
        let start = Instant::now();
        assert_eq!(scheduler.on_phone_frame(start, true), IdleGapAction::Yield);
        assert_eq!(scheduler.poll(start + ms(250), false), IdleGapAction::TakeSnapshot);
        assert!(!scheduler.idr_available());
        assert_eq!(scheduler.on_phone_frame(start + ms(300), false), IdleGapAction::Yield);
        assert_eq!(scheduler.on_phone_frame(start + ms(310), true), IdleGapAction::Yield);
        assert!(scheduler.idr_available());
        assert_eq!(scheduler.poll(start + ms(560), false), IdleGapAction::None);
        assert_eq!(scheduler.poll(start + ms(810), false), IdleGapAction::TakeSnapshot);
    }

    #[test]
    fn stats_serialize_as_privacy_safe_counters_only() {
        let stats = IdleGapStats {
            gaps_entered: 1,
            snapshots_triggered: 2,
            overlays_encoded: 3,
            pskips_emitted: 4,
            preemptions: 5,
            dropped_when_busy: 6,
        };
        let json = serde_json::to_value(stats).expect("stats serialize");
        let object = json.as_object().expect("stats are a JSON object");
        assert_eq!(object.len(), 6);
        for key in [
            "gaps_entered",
            "snapshots_triggered",
            "overlays_encoded",
            "pskips_emitted",
            "preemptions",
            "dropped_when_busy",
        ] {
            assert!(object.get(key).is_some_and(serde_json::Value::is_u64), "missing counter {key}");
        }
        assert_eq!(
            json,
            serde_json::json!({
                "gaps_entered": 1,
                "snapshots_triggered": 2,
                "overlays_encoded": 3,
                "pskips_emitted": 4,
                "preemptions": 5,
                "dropped_when_busy": 6,
            })
        );
        let text = serde_json::to_string(&stats).expect("stats serialize");
        for forbidden in ["phone", "id", "mac", "time", "frame", "ssid", "token"] {
            assert!(!text.to_ascii_lowercase().contains(forbidden), "unexpected key {forbidden}");
        }
    }
}
