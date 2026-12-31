use std::time::Duration;

/// Opt-in consumer-side bound for a music RTP send queue.
///
/// The RTP recorder measures its *standing* backlog (the minimum of queued
/// PCM plus encoded-but-unsent packets over one `sustain` window). Only when
/// that minimum stays above `high` for the whole window does it drop the
/// oldest complete packets still in the PCM ring, down to `target`. A queue
/// that merely bursts above `high` is never trimmed, and after a trim the
/// standing backlog sits at `target`, below `high`, so a steady producer
/// cannot cause recurring drops.
///
/// Never configure this for voice (telephony, speech recognition) or
/// microphone streams; the owner of the recorder selects it per stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BacklogTrim {
    /// Standing backlog retained after a trim.
    pub target: Duration,
    /// Standing backlog that must be exceeded for a whole window to trim.
    pub high: Duration,
    /// Observation window for the standing backlog.
    pub sustain: Duration,
}

impl BacklogTrim {
    /// `1`, `true`, `yes` or `on` enables the music low-latency mode.
    pub const ENABLE_ENV: &'static str = "CATPLAY_MUSIC_LOW_LATENCY";
    /// Optional target in milliseconds (default 150, clamped to 20..=2000).
    pub const TARGET_ENV: &'static str = "CATPLAY_MUSIC_LOW_LATENCY_TARGET_MS";
    pub const DEFAULT_TARGET: Duration = Duration::from_millis(150);
    const MIN_TARGET: Duration = Duration::from_millis(20);
    const MAX_TARGET: Duration = Duration::from_millis(2000);
    const MIN_HYSTERESIS: Duration = Duration::from_millis(50);
    const SUSTAIN: Duration = Duration::from_secs(1);

    /// Hysteresis band is half the target, at least 50 ms.
    pub fn with_target(target: Duration) -> Self {
        let target = target.clamp(Self::MIN_TARGET, Self::MAX_TARGET);
        Self {
            target,
            high: target + (target / 2).max(Self::MIN_HYSTERESIS),
            sustain: Self::SUSTAIN,
        }
    }

    /// Parse the opt-in mode from an environment lookup. Disabled unless
    /// explicitly enabled; an invalid target falls back to the default.
    pub fn from_env_with(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let enabled = get(Self::ENABLE_ENV)
            .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
        if !enabled {
            return None;
        }
        let target = get(Self::TARGET_ENV)
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(Self::DEFAULT_TARGET);
        Some(Self::with_target(target))
    }

    pub fn from_env() -> Option<Self> {
        Self::from_env_with(|key| std::env::var(key).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    }

    #[test]
    fn disabled_unless_explicitly_enabled() {
        assert_eq!(BacklogTrim::from_env_with(env(&[])), None);
        assert_eq!(BacklogTrim::from_env_with(env(&[(BacklogTrim::ENABLE_ENV, "0")])), None);
        assert_eq!(BacklogTrim::from_env_with(env(&[(BacklogTrim::TARGET_ENV, "80")])), None);
    }

    #[test]
    fn default_target_and_hysteresis() {
        let trim = BacklogTrim::from_env_with(env(&[(BacklogTrim::ENABLE_ENV, "1")])).unwrap();
        assert_eq!(trim.target, Duration::from_millis(150));
        assert_eq!(trim.high, Duration::from_millis(225));
        assert_eq!(trim.sustain, Duration::from_secs(1));
    }

    #[test]
    fn target_is_configurable_and_clamped() {
        let get = |target| {
            BacklogTrim::from_env_with(env(&[(BacklogTrim::ENABLE_ENV, " On "), (BacklogTrim::TARGET_ENV, target)])).unwrap()
        };
        assert_eq!(get("80").target, Duration::from_millis(80));
        assert_eq!(get("80").high, Duration::from_millis(130));
        assert_eq!(get("1").target, Duration::from_millis(20));
        assert_eq!(get("99999").target, Duration::from_millis(2000));
        assert_eq!(get("bogus").target, BacklogTrim::DEFAULT_TARGET);
    }
}
