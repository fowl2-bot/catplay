//! Safe receiver diagnostic presets. Detailed protocol packet dumps are
//! deliberately not enabled here: upstream Debug/Trace messages can include
//! personal media metadata and authentication/network material.
use std::sync::{OnceLock, atomic::{AtomicU8, Ordering}};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    #[default]
    Normal = 0,
    Diagnostic = 1,
    Trace = 2,
}

impl Level {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "normal" | "info" => Some(Self::Normal),
            "diagnostic" | "debug" => Some(Self::Diagnostic),
            "trace" => Some(Self::Trace),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self { Self::Normal=>"Normal", Self::Diagnostic=>"Diagnostic", Self::Trace=>"Trace" }
    }
    pub fn step(self, direction: i32) -> Self {
        Self::from_index((i32::from(self as u8) + direction.rem_euclid(3)).rem_euclid(3) as u8)
    }
    fn from_index(n: u8) -> Self {
        match n { 1=>Self::Diagnostic, 2=>Self::Trace, _=>Self::Normal }
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Normal as u8);
static OVERRIDE: OnceLock<Option<Level>> = OnceLock::new();

pub fn override_level() -> Option<Level> {
    *OVERRIDE.get_or_init(|| std::env::var("CATPLAY_LOG_LEVEL").ok().and_then(|s| Level::parse(&s)))
}
pub fn set_level(level: Level) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}
pub fn level() -> Level {
    override_level().unwrap_or_else(||Level::from_index(LEVEL.load(Ordering::Relaxed)))
}
pub fn diagnostic() -> bool { level() >= Level::Diagnostic }
pub fn trace() -> bool { level() >= Level::Trace }

pub fn video() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    diagnostic() || *FLAG.get_or_init(||std::env::var("CATPLAY_VIDEO_TRACE").as_deref()==Ok("1"))
}
pub fn audio() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    trace() || *FLAG.get_or_init(||std::env::var("CATPLAY_AUDIO_TRACE").as_deref()==Ok("1"))
}
pub fn controls() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    trace() || *FLAG.get_or_init(||std::env::var("CATPLAY_DESKTOP_CONTROL_TRACE").as_deref()==Ok("1"))
}
pub fn video_input() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    trace() || *FLAG.get_or_init(||std::env::var("CATPLAY_VIDEO_TRACE").as_deref()==Ok("1"))
}

/// Default-off audio-latency instrumentation gate. When disabled, hot-path
/// instrumentation must stay branch-cheap and allocation-free.
pub fn audio_latency() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("CATPLAY_AUDIO_LATENCY_DIAGNOSTICS").as_deref() == Ok("1")
            || std::env::var("CATPLAY_AUDIO_LATENCY_TRACE").as_deref() == Ok("1")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn levels_and_cycle() {
        assert_eq!(Level::default(), Level::Normal);
        assert_eq!(Level::Normal.step(1),Level::Diagnostic);
        assert_eq!(Level::Diagnostic.step(1),Level::Trace);
        assert_eq!(Level::Trace.step(1),Level::Normal);
        assert_eq!(Level::Normal.step(-1),Level::Trace);
        assert_eq!(Level::parse("DEBUG"),Some(Level::Diagnostic));
        assert_eq!(Level::parse("trace"),Some(Level::Trace));
        assert_eq!(Level::parse("bogus"),None);
    }
}
