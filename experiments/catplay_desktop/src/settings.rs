//! Persistent desktop receiver settings and display negotiation.
//!
//! Settings are persisted separately from secrets. Resolution negotiation
//! updates the actual advertised display/HID geometry; window resizing alone is
//! insufficient. Changes that require a new CarPlay session are surfaced as
//! explicit reconnect-required state.

use std::{
    fs,
    io,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub const SETTINGS_FILE_NAME: &str = "desktop-settings.json";
pub const DEFAULT_WIDTH: u16 = 800;
pub const DEFAULT_HEIGHT: u16 = 480;
pub const DEFAULT_FPS: u16 = 30;
pub const MAX_WIDTH: u16 = 1920;
pub const MAX_HEIGHT: u16 = 1080;
pub const MIN_WIDTH: u16 = 320;
pub const MIN_HEIGHT: u16 = 240;
pub const DEFAULT_VIDEO_QUEUE_FRAMES: u8 = 8;
pub const MIN_VIDEO_QUEUE_FRAMES: u8 = 2;
pub const MAX_VIDEO_QUEUE_FRAMES: u8 = 16;
pub const VIDEO_QUEUE_BYTES_STANDARD: usize = 2 * 1024 * 1024;
pub const VIDEO_QUEUE_BYTES_HIGH: usize = 4 * 1024 * 1024;

/// Real-parameter performance profiles binding negotiated display geometry,
/// frame rate, aspect ratio, and encoded access-unit queue bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformancePreset {
    LowLatency,
    Balanced,
    HighQuality,
}

impl PerformancePreset {
    pub const ALL: [Self; 3] = [Self::LowLatency, Self::Balanced, Self::HighQuality];

    pub fn label(self) -> &'static str {
        match self {
            Self::LowLatency => "low-latency",
            Self::Balanced => "balanced",
            Self::HighQuality => "high-quality",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::LowLatency => "Low latency",
            Self::Balanced => "Balanced",
            Self::HighQuality => "High quality",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "low-latency" | "low_latency" | "low" => Some(Self::LowLatency),
            "balanced" => Some(Self::Balanced),
            "high-quality" | "high_quality" | "high" => Some(Self::HighQuality),
            _ => None,
        }
    }

    pub fn display_width(self) -> u16 {
        match self {
            Self::LowLatency => 800,
            Self::Balanced => 1280,
            Self::HighQuality => 1920,
        }
    }

    pub fn display_height(self) -> u16 {
        match self {
            Self::LowLatency => 480,
            Self::Balanced => 720,
            Self::HighQuality => 1080,
        }
    }

    pub fn fps(self) -> u16 {
        match self {
            Self::LowLatency => 60,
            Self::Balanced | Self::HighQuality => 30,
        }
    }

    pub fn aspect_ratio(self) -> AspectRatio {
        match self {
            Self::LowLatency | Self::Balanced => AspectRatio::Auto,
            Self::HighQuality => AspectRatio::R16x9,
        }
    }

    pub fn video_queue_frames(self) -> u8 {
        match self {
            Self::LowLatency => 4,
            Self::Balanced => 8,
            Self::HighQuality => 12,
        }
    }

    /// Apply all real controllable parameters associated with this preset.
    pub fn apply(self, settings: &mut DesktopSettings) {
        settings.display_width = self.display_width();
        settings.display_height = self.display_height();
        settings.fps = self.fps();
        settings.aspect_ratio = self.aspect_ratio();
        settings.video_queue_frames = self.video_queue_frames();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectRatio {
    Auto,
    R16x9,
    R16x10,
    R4x3,
    Native,
}

impl AspectRatio {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::R16x9 => "16:9",
            Self::R16x10 => "16:10",
            Self::R4x3 => "4:3",
            Self::Native => "native",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "16:9" | "16x9" | "r16x9" => Some(Self::R16x9),
            "16:10" | "16x10" | "r16x10" => Some(Self::R16x10),
            "4:3" | "4x3" | "r4x3" => Some(Self::R4x3),
            "native" => Some(Self::Native),
            _ => None,
        }
    }

    pub fn ratio(self, width: u16, height: u16) -> Option<f64> {
        match self {
            Self::Auto | Self::Native => {
                if width == 0 || height == 0 {
                    None
                } else {
                    Some(f64::from(width) / f64::from(height))
                }
            }
            Self::R16x9 => Some(16.0 / 9.0),
            Self::R16x10 => Some(16.0 / 10.0),
            Self::R4x3 => Some(4.0 / 3.0),
        }
    }
}

impl Default for AspectRatio {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    Auto,
    SystemDefault,
    Pulse,
    Session,
    Disabled,
}

impl AudioBackend {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::SystemDefault => "system-default",
            Self::Pulse => "pulse",
            Self::Session => "session",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "system-default" | "system_default" | "default" | "cpal" => Some(Self::SystemDefault),
            "pulse" | "pipewire-pulse" => Some(Self::Pulse),
            "session" => Some(Self::Session),
            "disabled" | "off" | "none" => Some(Self::Disabled),
            _ => None,
        }
    }
}

impl Default for AudioBackend {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Windowed,
    Fullscreen,
}

impl WindowMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Fullscreen => "fullscreen",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "windowed" | "window" => Some(Self::Windowed),
            "fullscreen" | "full-screen" | "full_screen" => Some(Self::Fullscreen),
            _ => None,
        }
    }
}

impl Default for WindowMode {
    fn default() -> Self {
        Self::Windowed
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PanelMode {
    #[default]
    Fullscreen,
    Right,
    Bottom,
}

impl PanelMode {
    pub const ALL: [Self; 3] = [Self::Fullscreen, Self::Right, Self::Bottom];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSettings {
    pub display_width: u16,
    pub display_height: u16,
    pub fps: u16,
    pub aspect_ratio: AspectRatio,
    /// Advertised driver side; false preserves legacy left-hand-drive default.
    pub right_hand_drive: bool,
    /// None omits the initial nightMode field (not an ambient sensor).
    pub initial_night_mode: Option<bool>,
    /// Maximum buffered encoded video frames before keyframe-resync reset.
    pub video_queue_frames: u8,
    pub panel_mode: PanelMode,
    /// Share of the window width (Right) or height (Bottom).
    pub panel_size_percent: u8,
    pub window_mode: WindowMode,
    pub window_width: u32,
    pub window_height: u32,
    /// Explicit physical monitor preference; None follows the nearest monitor.
    pub monitor: Option<String>,
    /// Last explicitly saved windowed origin in desktop coordinates.
    pub window_position: Option<(i32,i32)>,
    pub audio_backend: AudioBackend,
    pub audio_device: Option<String>,
    /// Exact input endpoint name. None follows the system default.
    pub microphone_device: Option<String>,
    pub volume_percent: u8,
    pub log_level: crate::diagnostics::Level,
    pub auto_reconnect: bool,
    /// Allow HEVC when the native decoder passes its self-test (restart to apply).
    pub allow_hevc: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            display_width: DEFAULT_WIDTH,
            display_height: DEFAULT_HEIGHT,
            fps: DEFAULT_FPS,
            aspect_ratio: AspectRatio::Auto,
            right_hand_drive: false,
            initial_night_mode: None,
            video_queue_frames: DEFAULT_VIDEO_QUEUE_FRAMES,
            panel_mode: PanelMode::default(),
            panel_size_percent: 30,
            window_mode: WindowMode::Windowed,
            window_width: 1280,
            window_height: 720,
            monitor: None,
            window_position: None,
            audio_backend: AudioBackend::Auto,
            audio_device: None,
            microphone_device: None,
            volume_percent: 100,
            log_level: crate::diagnostics::Level::Normal,
            auto_reconnect: true,
            allow_hevc: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedDisplay {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub aspect_ratio: AspectRatio,
}

impl NegotiatedDisplay {
    pub fn hid_descriptor(&self) -> Vec<u8> {
        catplay_hid::TouchScreenSingleReport::descriptor(self.width, self.height).to_vec()
    }
}

/// Gate proactive invitations without disabling incoming connections. A manual
/// request temporarily permits invitations even when automatic reconnect is off.
#[derive(Default)]
pub struct ReconnectPolicy {
    manual_until: Option<std::time::Instant>,
}

impl ReconnectPolicy {
    pub fn request(&mut self, now: std::time::Instant) {
        self.manual_until = Some(now + std::time::Duration::from_secs(60));
    }

    pub fn invites_blocked(&mut self, automatic: bool, receiving: bool, now: std::time::Instant) -> bool {
        if receiving || self.manual_until.is_some_and(|deadline| now >= deadline) {
            self.manual_until = None;
        }
        !automatic && self.manual_until.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsChange {
    pub previous: DesktopSettings,
    pub current: DesktopSettings,
    pub reconnect_required: bool,
    pub display_changed: bool,
}

#[derive(Debug)]
pub enum SettingsError {
    Io(io::Error),
    Json(serde_json::Error),
    Invalid(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "settings I/O error: {e}"),
            Self::Json(e) => write!(f, "settings JSON error: {e}"),
            Self::Invalid(msg) => write!(f, "invalid settings: {msg}"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<io::Error> for SettingsError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for SettingsError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl DesktopSettings {
    pub fn validate(&self) -> Result<(), SettingsError> {
        if !(MIN_WIDTH..=MAX_WIDTH).contains(&self.display_width) {
            return Err(SettingsError::Invalid(format!(
                "display_width {} out of range {}..={}",
                self.display_width, MIN_WIDTH, MAX_WIDTH
            )));
        }
        if !(MIN_HEIGHT..=MAX_HEIGHT).contains(&self.display_height) {
            return Err(SettingsError::Invalid(format!(
                "display_height {} out of range {}..={}",
                self.display_height, MIN_HEIGHT, MAX_HEIGHT
            )));
        }
        if !(1..=120).contains(&self.fps) {
            return Err(SettingsError::Invalid(format!("fps {} out of range 1..=120", self.fps)));
        }
        if !(MIN_VIDEO_QUEUE_FRAMES..=MAX_VIDEO_QUEUE_FRAMES).contains(&self.video_queue_frames) {
            return Err(SettingsError::Invalid(format!(
                "video_queue_frames {} out of range {}..={}",
                self.video_queue_frames, MIN_VIDEO_QUEUE_FRAMES, MAX_VIDEO_QUEUE_FRAMES
            )));
        }
        if !(1..=100).contains(&self.panel_size_percent) {
            return Err(SettingsError::Invalid("panel_size_percent out of range 1..=100".into()));
        }
        if !(1..=8192).contains(&self.window_width) || !(1..=8192).contains(&self.window_height) {
            return Err(SettingsError::Invalid("window dimensions must be within 1..=8192".into()));
        }
        if self.monitor.as_ref().is_some_and(|id| id.is_empty() || id.len()>1024 || id.contains('\0')) {
            return Err(SettingsError::Invalid("invalid monitor identity".into()));
        }
        if self.window_position.is_some_and(|(x,y)| !(-100_000..=100_000).contains(&x) || !(-100_000..=100_000).contains(&y)) {
            return Err(SettingsError::Invalid("invalid window position".into()));
        }
        if self.volume_percent > 100 {
            return Err(SettingsError::Invalid(format!(
                "volume_percent {} out of range 0..=100",
                self.volume_percent
            )));
        }
        if let Some(device) = &self.audio_device {
            if matches!(self.audio_backend, AudioBackend::Pulse | AudioBackend::Session) {
                return Err(SettingsError::Invalid("named device requires CPAL output".into()));
            }
            if device.trim().is_empty() {
                return Err(SettingsError::Invalid("audio_device must not be empty when set".into()));
            }
            if device.len() > 256 {
                return Err(SettingsError::Invalid("audio_device too long".into()));
            }
        }
        if self.microphone_device.as_ref().is_some_and(|name| {
            name.trim().is_empty() || name.len() > 256 || name.contains('\0')
        }) {
            return Err(SettingsError::Invalid("invalid microphone endpoint name".into()));
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.display_width = self.display_width.clamp(MIN_WIDTH, MAX_WIDTH);
        self.display_height = self.display_height.clamp(MIN_HEIGHT, MAX_HEIGHT);
        self.fps = self.fps.clamp(1, 120);
        self.video_queue_frames = self.video_queue_frames.clamp(MIN_VIDEO_QUEUE_FRAMES, MAX_VIDEO_QUEUE_FRAMES);
        self.volume_percent = self.volume_percent.min(100);
        self.panel_size_percent = self.panel_size_percent.clamp(1, 100);
        self.window_width = self.window_width.clamp(1, 8192);
        self.window_height = self.window_height.clamp(1, 8192);
        self.audio_device = self.audio_device.and_then(|d| {
            let trimmed = d.trim();
            if trimmed.is_empty() || trimmed.len() > 256 {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
        self
    }

    pub fn negotiated_display(&self) -> NegotiatedDisplay {
        // Explicit aspect modes select an exact integer-ratio raster, preserving
        // the requested width as closely as the supported bounds permit.
        let ratio = match self.aspect_ratio {
            AspectRatio::R16x9 => Some((16u16, 9u16)),
            AspectRatio::R16x10 => Some((16, 10)),
            AspectRatio::R4x3 => Some((4, 3)),
            AspectRatio::Auto | AspectRatio::Native => None,
        };
        let (width, height) = match ratio {
            Some((x, y)) => {
                // NV12/H.264 4:2:0 require even visible dimensions. Scale
                // the primitive ratio by two to preserve exact aspect.
                let (x, y) = (x * 2, y * 2);
                let min = MIN_WIDTH.div_ceil(x).max(MIN_HEIGHT.div_ceil(y));
                let max = (MAX_WIDTH / x).min(MAX_HEIGHT / y);
                let scale = ((u32::from(self.display_width) + u32::from(x) / 2)
                    / u32::from(x)).clamp(u32::from(min), u32::from(max)) as u16;
                (x * scale, y * scale)
            }
            None => (self.display_width, self.display_height),
        };
        NegotiatedDisplay {
            width,
            height,
            fps: self.fps,
            aspect_ratio: self.aspect_ratio,
        }
    }

    pub fn effective_video_queue_frames(&self) -> usize {
        usize::from(self.video_queue_frames.clamp(MIN_VIDEO_QUEUE_FRAMES, MAX_VIDEO_QUEUE_FRAMES))
    }

    pub fn video_queue_bytes(&self) -> usize {
        if self.effective_video_queue_frames() > usize::from(DEFAULT_VIDEO_QUEUE_FRAMES)
            || self.display_width >= MAX_WIDTH
        {
            VIDEO_QUEUE_BYTES_HIGH
        } else {
            VIDEO_QUEUE_BYTES_STANDARD
        }
    }

    /// Derive matching performance preset from real settings; returns None
    /// (Custom) whenever any preset-governed field was adjusted manually.
    pub fn performance_preset(&self) -> Option<PerformancePreset> {
        PerformancePreset::ALL.into_iter().find(|p| {
            self.display_width == p.display_width()
                && self.display_height == p.display_height()
                && self.fps == p.fps()
                && self.aspect_ratio == p.aspect_ratio()
                && self.video_queue_frames == p.video_queue_frames()
        })
    }

    pub fn display_negotiation_changed(&self, other: &Self) -> bool {
        let a = self.negotiated_display();
        let b = other.negotiated_display();
        (a.width, a.height, a.fps) != (b.width, b.height, b.fps)
    }

    pub fn reconnect_required_for(&self, other: &Self) -> bool {
        self.display_negotiation_changed(other)
            || self.right_hand_drive != other.right_hand_drive
            || self.initial_night_mode != other.initial_night_mode
    }

    pub fn change_from(&self, previous: DesktopSettings) -> SettingsChange {
        let reconnect_required = self.reconnect_required_for(&previous);
        let display_changed = self.display_negotiation_changed(&previous);
        SettingsChange {
            previous,
            current: self.clone(),
            reconnect_required,
            display_changed,
        }
    }

    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "display_width": self.display_width,
            "display_height": self.display_height,
            "fps": self.fps,
            "aspect_ratio": self.aspect_ratio.label(),
            "right_hand_drive": self.right_hand_drive,
            "initial_night_mode": self.initial_night_mode,
            "video_queue_frames": self.video_queue_frames,
            "panel_mode": self.panel_mode.label(),
            "panel_size_percent": self.panel_size_percent,
            "window_mode": self.window_mode.label(),
            "window_width": self.window_width,
            "window_height": self.window_height,
            "monitor": self.monitor,
            "window_position": self.window_position,
            "audio_backend": self.audio_backend.label(),
            "audio_device": self.audio_device,
            "microphone_device": self.microphone_device,
            "volume_percent": self.volume_percent,
            "log_level": self.log_level.label().to_ascii_lowercase(),
            // Older builds still understand their binary diagnostic toggle.
            "trace_enabled": self.log_level >= crate::diagnostics::Level::Diagnostic,
            "auto_reconnect": self.auto_reconnect,
            "allow_hevc": self.allow_hevc,
        })
    }

    pub fn from_json_value(v: &serde_json::Value) -> Result<Self, SettingsError> {
        let obj = v.as_object().ok_or_else(|| SettingsError::Invalid("settings must be a JSON object".into()))?;
        let mut s = DesktopSettings::default();
        if let Some(x) = obj.get("display_width") { s.display_width = json_u16(x, "display_width")?; }
        if let Some(x) = obj.get("display_height") { s.display_height = json_u16(x, "display_height")?; }
        if let Some(x) = obj.get("fps") { s.fps = json_u16(x, "fps")?; }
        if let Some(x) = obj.get("aspect_ratio") {
            let raw = x.as_str().ok_or_else(|| SettingsError::Invalid("aspect_ratio must be string".into()))?;
            s.aspect_ratio = AspectRatio::parse(raw).ok_or_else(|| SettingsError::Invalid(format!("unknown aspect_ratio: {raw}")))?;
        }
        if let Some(x) = obj.get("right_hand_drive") {
            s.right_hand_drive = x.as_bool().ok_or_else(|| SettingsError::Invalid("right_hand_drive must be boolean".into()))?;
        }
        if let Some(x) = obj.get("initial_night_mode") {
            s.initial_night_mode = if x.is_null() { None } else { Some(x.as_bool().ok_or_else(|| SettingsError::Invalid("initial_night_mode must be boolean or null".into()))?) };
        }
        if let Some(x) = obj.get("video_queue_frames") {
            s.video_queue_frames = json_u8(x, "video_queue_frames")?;
        }
        if let Some(x) = obj.get("panel_mode") {
            let raw = x.as_str()
                .ok_or_else(|| SettingsError::Invalid("panel_mode must be string".into()))?;
            s.panel_mode = PanelMode::ALL.into_iter().find(|mode| mode.label() == raw)
                .ok_or_else(|| SettingsError::Invalid(format!("unknown panel_mode: {raw}")))?;
        }
        if let Some(x) = obj.get("panel_size_percent") {
            s.panel_size_percent = json_u8(x, "panel_size_percent")?;
        }
        if let Some(x) = obj.get("window_mode") {
            let raw = x.as_str().ok_or_else(|| SettingsError::Invalid("window_mode must be string".into()))?;
            s.window_mode = WindowMode::parse(raw).ok_or_else(|| SettingsError::Invalid(format!("unknown window_mode: {raw}")))?;
        }
        if let Some(x) = obj.get("window_width") { s.window_width = json_u32(x, "window_width")?; }
        if let Some(x) = obj.get("window_height") { s.window_height = json_u32(x, "window_height")?; }
        if let Some(x) = obj.get("monitor") {
            s.monitor = match x {
                serde_json::Value::Null => None,
                serde_json::Value::String(id) => Some(id.clone()),
                _ => return Err(SettingsError::Invalid("monitor must be string or null".into())),
            };
        }
        if let Some(x) = obj.get("window_position").filter(|x| !x.is_null()) {
            let a=x.as_array().filter(|a| a.len()==2).ok_or_else(||SettingsError::Invalid("window_position must contain two coordinates".into()))?;
            let coord=|v:&serde_json::Value| v.as_i64().and_then(|n|i32::try_from(n).ok()).ok_or_else(||SettingsError::Invalid("invalid window coordinate".into()));
            s.window_position=Some((coord(&a[0])?,coord(&a[1])?));
        }
        if let Some(x) = obj.get("audio_backend") {
            let raw = x.as_str().ok_or_else(|| SettingsError::Invalid("audio_backend must be string".into()))?;
            s.audio_backend = AudioBackend::parse(raw).ok_or_else(|| SettingsError::Invalid(format!("unknown audio_backend: {raw}")))?;
        }
        if let Some(x) = obj.get("audio_device") {
            s.audio_device = match x {
                serde_json::Value::Null => None,
                serde_json::Value::String(sv) => Some(sv.clone()),
                _ => return Err(SettingsError::Invalid("audio_device must be string or null".into())),
            };
        }
        if let Some(x) = obj.get("microphone_device").filter(|value| !value.is_null()) {
            s.microphone_device = Some(x.as_str().ok_or_else(|| {
                SettingsError::Invalid("microphone_device must be string or null".into())
            })?.to_owned());
        }
        if let Some(x) = obj.get("volume_percent") { s.volume_percent = json_u8(x, "volume_percent")?; }
        if let Some(x) = obj.get("log_level") {
            let raw = x.as_str().ok_or_else(|| SettingsError::Invalid("log_level must be string".into()))?;
            s.log_level = crate::diagnostics::Level::parse(raw).ok_or_else(|| SettingsError::Invalid("unknown log_level".into()))?;
        } else if let Some(x) = obj.get("trace_enabled") {
            // The old toggle enabled periodic media statistics, not full trace.
            if json_bool(x, "trace_enabled")? { s.log_level = crate::diagnostics::Level::Diagnostic; }
        }
        if let Some(x) = obj.get("auto_reconnect") { s.auto_reconnect = json_bool(x, "auto_reconnect")?; }
        if let Some(x) = obj.get("allow_hevc") { s.allow_hevc = json_bool(x, "allow_hevc")?; }
        s.validate()?;
        Ok(s)
    }
}

fn json_u16(v: &serde_json::Value, name: &str) -> Result<u16, SettingsError> {
    let n = v.as_u64().ok_or_else(|| SettingsError::Invalid(format!("{name} must be unsigned integer")))?;
    u16::try_from(n).map_err(|_| SettingsError::Invalid(format!("{name} out of range")))
}
fn json_u32(v: &serde_json::Value, name: &str) -> Result<u32, SettingsError> {
    let n = v.as_u64().ok_or_else(|| SettingsError::Invalid(format!("{name} must be unsigned integer")))?;
    u32::try_from(n).map_err(|_| SettingsError::Invalid(format!("{name} out of range")))
}
fn json_u8(v: &serde_json::Value, name: &str) -> Result<u8, SettingsError> {
    let n = v.as_u64().ok_or_else(|| SettingsError::Invalid(format!("{name} must be unsigned integer")))?;
    u8::try_from(n).map_err(|_| SettingsError::Invalid(format!("{name} out of range")))
}
fn json_bool(v: &serde_json::Value, name: &str) -> Result<bool, SettingsError> {
    v.as_bool().ok_or_else(|| SettingsError::Invalid(format!("{name} must be boolean")))
}

/// Platform user configuration directory for this app.
///
/// `XDG_CONFIG_HOME` (non-empty) wins on every platform. On Windows the
/// per-user roaming config directory is used (`%APPDATA%`, i.e.
/// `%USERPROFILE%\AppData\Roaming`, falling back to `%USERPROFILE%`, then
/// `HOME`); `HOME` is only a last resort. On Unix, `$HOME/.config` is used.
///
/// Ownership is *not* asserted here; [`save_settings`] re-verifies the
/// directory (no symlink components, owned by the effective user, not
/// group/world-writable) before writing.
pub fn default_config_dir() -> Option<PathBuf> {
    config_dir_from_env(cfg!(windows), |key| std::env::var_os(key))
}

/// Pure core of [`default_config_dir`], parameterized for testability.
pub fn config_dir_from_env(windows: bool, get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    fn non_empty(v: Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
        v.filter(|s| !s.is_empty())
    }
    if let Some(dir) = non_empty(get("XDG_CONFIG_HOME")) {
        return Some(PathBuf::from(dir).join("catplay"));
    }
    if windows {
        // Native Windows user config directory; never a bare XDG/HOME guess.
        if let Some(appdata) = non_empty(get("APPDATA")) {
            return Some(PathBuf::from(appdata).join("catplay"));
        }
        if let Some(profile) = non_empty(get("USERPROFILE")) {
            return Some(PathBuf::from(profile).join("AppData").join("Roaming").join("catplay"));
        }
    }
    non_empty(get("HOME")).map(|home| {
        let base = PathBuf::from(home);
        if windows { base.join("AppData").join("Roaming").join("catplay") } else { base.join(".config").join("catplay") }
    })
}

pub fn default_settings_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join(SETTINGS_FILE_NAME))
}

pub fn load_settings(path: &Path) -> Result<DesktopSettings, SettingsError> {
    let bytes = fs::read(path)?;
    let v: serde_json::Value = serde_json::from_slice(&bytes)?;
    DesktopSettings::from_json_value(&v)
}

pub fn load_settings_or_default(path: &Path) -> Result<DesktopSettings, SettingsError> {
    match load_settings(path) {
        Ok(s) => Ok(s),
        Err(SettingsError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(DesktopSettings::default()),
        Err(e) => Err(e),
    }
}

/// Atomically persist settings.
///
/// On Unix, reject untrusted directory ancestry before creating settings,
/// including when the receiver runs elevated. On Windows the path checks
/// are best-effort; elevated writes in a user-controlled directory require
/// an ACL/reparse-safe backend before they can be considered secure:
///
/// * on Unix each ancestor is verified before creating the next component;
///   the final directory must be owned by the effective user and not
///   group/world-writable; symlink components are rejected;
/// * a temp file is created **exclusively** (`create_new`, never following a
///   symlink) with a unique candidate name inside the verified directory, with
///   `0600` permissions on Unix; a pre-existing predictable `*.tmp` sibling
///   (the old vulnerable layout) is never opened;
/// * contents are written, `sync_all`ed, and atomically `rename`d over the
///   destination — replacing a symlink **at** the destination itself rather
///   than writing through it to an arbitrary target; the temp is removed on
///   any failure, so nothing partial is left behind;
/// * the containing directory is `sync_all`ed on Unix so the rename is
///   durable.
pub fn save_settings(path: &Path, settings: &DesktopSettings) -> Result<(), SettingsError> {
    settings.validate()?;
    let mut json = serde_json::to_vec_pretty(&settings.to_json_value())?;
    json.push(b'\n');
    atomic_save(path, &json)?;
    Ok(())
}

/// Atomically save non-secret user configuration using the settings path checks.
pub fn atomic_save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = match path.file_name() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "settings path has no file name")),
    };
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    #[cfg(unix)]
    let parent = prepare_unix_config_dir(&parent)?;
    #[cfg(not(unix))]
    let parent = {
        verify_no_symlink_components(&parent)?;
        fs::create_dir_all(&parent)?;
        canonical_verified_dir(&parent)?
    };
    let destination = parent.join(&file_name);
    let tmp = create_exclusive_temp(&parent, &file_name, bytes)?;
    match fs::rename(&tmp, &destination) {
        Ok(()) => {}
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    sync_dir(&parent)?;
    Ok(())
}

/// Establish trust from the root down before creating or opening a child.
/// For another unprivileged uid, a trusted non-writable ancestor prevents
/// replacement; a trusted sticky ancestor (e.g. /tmp) protects entries owned
/// by root or the effective uid. Never traverse an untrusted-owned ancestor.
#[cfg(unix)]
fn prepare_unix_config_dir(dir: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let absolute = if dir.is_absolute() { dir.to_path_buf() } else { std::env::current_dir()?.join(dir) };
    // Reject traversal before even creating a directory.
    if absolute.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "parent traversal in config path"));
    }
    let uid = effective_uid();
    let mut current = PathBuf::new();
    let mut components = absolute.components().peekable();
    while let Some(component) = components.next() {
        current.push(component.as_os_str());
        let md = match fs::symlink_metadata(&current) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // The parent has already been checked. create_dir is exclusive;
                // if another process wins the race, verify the actual entry.
                match fs::DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => {},
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
                    Err(e) => return Err(e),
                }
                fs::symlink_metadata(&current)?
            }
            Err(e) => return Err(e),
        };
        let final_dir = components.peek().is_none();
        let trusted_owner = md.uid() == uid || (!final_dir && md.uid() == 0);
        let writable_by_others = md.mode() & 0o022 != 0;
        let trusted_sticky = !final_dir && md.mode() & 0o1000 != 0;
        if md.file_type().is_symlink() || !md.is_dir() || !trusted_owner
            || (writable_by_others && !trusted_sticky)
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                format!("refusing untrusted config path component: {}", current.display())));
        }
    }
    Ok(current)
}

#[cfg(not(unix))]
/// Fail if any existing component of `dir` is a symlink.
fn verify_no_symlink_components(dir: &Path) -> io::Result<()> {
    let mut acc = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(prefix) => {
                // A Windows drive/UNC prefix alone is not a filesystem entry.
                // In particular, symlink_metadata(r"\\?\C:") fails with
                // ERROR_INVALID_FUNCTION. Validate the rooted path instead.
                if !dir.is_absolute() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput,
                        "drive-relative settings path is not supported"));
                }
                acc.push(prefix.as_os_str());
                continue;
            }
            Component::RootDir => acc.push(comp.as_os_str()),
            Component::CurDir => {}
            // `..` inside a verified tree can escape it; resolve lexically then
            // re-check the resolved target below instead of trusting components.
            Component::ParentDir => acc.push(".."),
            Component::Normal(part) => acc.push(part),
        }
        match fs::symlink_metadata(&acc) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing symlinked config path component: {}", acc.display()),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
/// Canonicalize `dir`, re-check component symlinks on the resolved path, and
/// verify ownership; returns the verified directory to create the temp in.
fn canonical_verified_dir(dir: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(dir)?;
    verify_no_symlink_components(&canonical)?;
    let md = fs::symlink_metadata(&canonical)?;
    let facts = DirFacts::from_metadata(&md);
    if !dir_facts_secure(&facts, effective_uid()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to write in unverified config directory: {}", canonical.display()),
        ));
    }
    Ok(canonical)
}

/// Facts extracted from directory metadata, separated for pure testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirFacts {
    pub is_symlink: bool,
    pub is_dir: bool,
    /// Unix owner uid; `None` on platforms without uid ownership (e.g. Windows).
    pub uid: Option<u32>,
    /// Unix permission bits; `None` where not applicable.
    pub mode: Option<u32>,
}

impl DirFacts {
    fn from_metadata(md: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                is_symlink: md.file_type().is_symlink(),
                is_dir: md.is_dir(),
                uid: Some(md.uid()),
                mode: Some(md.mode() & 0o777),
            }
        }
        #[cfg(not(unix))]
        {
            Self { is_symlink: md.file_type().is_symlink(), is_dir: md.is_dir(), uid: None, mode: None }
        }
    }
}

/// Secure-directory policy: never a symlink, really a directory, owned by the
/// effective user, and not writable by group or other.
pub(crate) fn dir_facts_secure(f: &DirFacts, euid: u32) -> bool {
    if f.is_symlink || !f.is_dir {
        return false;
    }
    if let Some(uid) = f.uid {
        if uid != euid {
            return false;
        }
    }
    if let Some(mode) = f.mode {
        // Reject group/world-writable dirs: others could swap in symlinks.
        if mode & 0o022 != 0 {
            return false;
        }
    }
    true
}

/// Effective uid on Unix; `0` elsewhere (no uid ownership check).
fn effective_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is a POSIX libc call with no preconditions.
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create a fresh temp sibling exclusively and write `bytes`.
///
/// `create_new` (O_EXCL) never follows a symlink and never truncates an
/// existing file; the temp is created inside the already-verified directory.
/// On any error the partial temp is removed.
fn create_exclusive_temp(dir: &Path, file_name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<PathBuf> {
    let pid = std::process::id();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let stem = file_name.to_string_lossy();
    for _ in 0..128u32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{stem}.{pid}.{nanos}.{seq}.tmp"));
        let mut open = fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let mut file = match open.open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = (|| -> io::Result<()> {
            io::Write::write_all(&mut file, bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        match result {
            Ok(()) => return Ok(tmp),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not create exclusive temp file"))
}

/// On Unix, do not acknowledge a durable save if directory fsync failed.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    { fs::File::open(dir)?.sync_all() }
    #[cfg(not(unix))]
    { let _ = dir; Ok(()) }
}

pub fn settings_summary(settings: &DesktopSettings) -> String {
    format!(
        "preset={} display={}x{}@{} aspect={} queue_frames={} window={} audio={} volume={} logging={} auto_reconnect={}",
        settings.performance_preset().map_or("custom", PerformancePreset::label),
        settings.display_width,
        settings.display_height,
        settings.fps,
        settings.aspect_ratio.label(),
        settings.video_queue_frames,
        settings.window_mode.label(),
        settings.audio_backend.label(),
        settings.volume_percent,
        settings.log_level.label(),
        settings.auto_reconnect,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(windows)]
    #[test]
    fn windows_canonical_config_save_and_replace() {
        let path = temp_path("windows-canonical");
        let mut settings = DesktopSettings::default();
        save_settings(&path, &settings).unwrap();
        let canonical = fs::canonicalize(path.parent().unwrap()).unwrap().join(path.file_name().unwrap());
        settings.volume_percent = 73;
        save_settings(&canonical, &settings).unwrap();
        assert_eq!(load_settings(&canonical).unwrap(), settings);
        fs::remove_file(&canonical).unwrap();
        fs::remove_dir(canonical.parent().unwrap()).unwrap();
    }

    fn temp_path(name: &str) -> PathBuf {
        // Settings are only persisted into verified private directories:
        // create a per-test owned subdir rather than a file directly in the
        // shared, world-writable system temp dir.
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("catplay-desktop-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    #[test]
    fn defaults_are_valid_and_stable() {
        let s = DesktopSettings::default();
        s.validate().unwrap();
        assert_eq!(s.display_width, 800);
        assert_eq!(s.display_height, 480);
        assert_eq!(s.fps, 30);
        assert_eq!(s.aspect_ratio, AspectRatio::Auto);
        assert_eq!(s.window_mode, WindowMode::Windowed);
        assert_eq!(s.volume_percent, 100);
        assert_eq!(s.log_level, crate::diagnostics::Level::Normal);
        assert_eq!(s.video_queue_frames, DEFAULT_VIDEO_QUEUE_FRAMES);
        assert_eq!(s.video_queue_bytes(), VIDEO_QUEUE_BYTES_STANDARD);
        assert_eq!(s.performance_preset(), None);
    }

    #[test]
    fn driver_side_persists_and_requires_reconnect() {
        let left = DesktopSettings::from_json_value(&serde_json::json!({})).unwrap();
        assert!(!left.right_hand_drive);
        let mut right = left.clone();
        right.right_hand_drive = true;
        assert!(right.reconnect_required_for(&left));
        assert!(!right.display_negotiation_changed(&left));
        assert_eq!(DesktopSettings::from_json_value(&right.to_json_value()).unwrap(), right);
        assert!(DesktopSettings::from_json_value(&serde_json::json!({"right_hand_drive":"yes"})).is_err());
    }

    #[test]
    fn initial_appearance_roundtrip_and_reconnect() {
        let original = DesktopSettings::from_json_value(&serde_json::json!({})).unwrap();
        assert_eq!(original.initial_night_mode, None);
        for value in [None, Some(false), Some(true)] {
            let mut settings = original.clone();
            settings.initial_night_mode = value;
            assert_eq!(DesktopSettings::from_json_value(&settings.to_json_value()).unwrap(), settings);
            assert_eq!(settings.reconnect_required_for(&original), value.is_some());
            assert!(!settings.display_negotiation_changed(&original));
        }
        assert!(DesktopSettings::from_json_value(&serde_json::json!({"initial_night_mode":"auto"})).is_err());
    }

    #[test]
    fn performance_presets_apply_and_detect_custom_on_manual_edit() {
        let mut s = DesktopSettings::default();
        for preset in PerformancePreset::ALL {
            preset.apply(&mut s);
            s.validate().unwrap();
            assert_eq!(s.performance_preset(), Some(preset));
            let json = s.to_json_value();
            assert_eq!(DesktopSettings::from_json_value(&json).unwrap(), s);
        }

        PerformancePreset::LowLatency.apply(&mut s);
        assert_eq!((s.display_width, s.display_height, s.fps, s.video_queue_frames), (800, 480, 60, 4));
        assert_eq!(s.video_queue_bytes(), VIDEO_QUEUE_BYTES_STANDARD);

        let mut balanced = DesktopSettings::default();
        PerformancePreset::Balanced.apply(&mut balanced);
        assert_eq!((balanced.display_width, balanced.display_height, balanced.fps, balanced.video_queue_frames), (1280, 720, 30, 8));
        assert_eq!(balanced.video_queue_bytes(), VIDEO_QUEUE_BYTES_STANDARD);
        assert!(balanced.reconnect_required_for(&s));

        let mut hq = DesktopSettings::default();
        PerformancePreset::HighQuality.apply(&mut hq);
        assert_eq!((hq.display_width, hq.display_height, hq.fps, hq.aspect_ratio, hq.video_queue_frames), (1920, 1080, 30, AspectRatio::R16x9, 12));
        assert_eq!(hq.video_queue_bytes(), VIDEO_QUEUE_BYTES_HIGH);
        assert!(hq.reconnect_required_for(&balanced));

        hq.fps = 45;
        assert_eq!(hq.performance_preset(), None);
        PerformancePreset::Balanced.apply(&mut hq);
        hq.video_queue_frames = 10;
        assert_eq!(hq.performance_preset(), None);
        assert_eq!(hq.video_queue_bytes(), VIDEO_QUEUE_BYTES_HIGH);
    }

    #[test]
    fn legacy_settings_json_defaults_video_queue_frames_and_rejects_out_of_range() {
        let legacy = serde_json::json!({
            "display_width": 1280,
            "display_height": 720,
            "fps": 30
        });
        let loaded = DesktopSettings::from_json_value(&legacy).unwrap();
        assert_eq!(loaded.video_queue_frames, DEFAULT_VIDEO_QUEUE_FRAMES);
        assert_eq!(loaded.performance_preset(), Some(PerformancePreset::Balanced));

        for bad in [0u8, 1, 17] {
            let mut s = DesktopSettings::default();
            s.video_queue_frames = bad;
            assert!(s.validate().is_err());
            let clamped = s.sanitized();
            assert!((MIN_VIDEO_QUEUE_FRAMES..=MAX_VIDEO_QUEUE_FRAMES).contains(&clamped.video_queue_frames));
        }
    }

    #[test]
    fn log_level_migrates_legacy_toggle_and_prefers_new_field() {
        use crate::diagnostics::Level;
        for (json,level) in [
            (serde_json::json!({"trace_enabled":true}),Level::Diagnostic),
            (serde_json::json!({"trace_enabled":false}),Level::Normal),
            (serde_json::json!({"trace_enabled":true,"log_level":"normal"}),Level::Normal),
            (serde_json::json!({"log_level":"trace"}),Level::Trace),
        ] {
            assert_eq!(DesktopSettings::from_json_value(&json).unwrap().log_level,level);
        }
        assert!(DesktopSettings::from_json_value(&serde_json::json!({"log_level":"unknown"})).is_err());
    }

    #[test]
    fn physical_placement_is_not_a_protocol_display_change() {
        let before=DesktopSettings::default();
        let mut after=before.clone();
        after.monitor=Some("fixture-monitor-interface".into());
        after.window_position=Some((-1500,100));
        after.window_width=1600;
        after.window_height=900;
        assert!(!after.reconnect_required_for(&before));
        assert_eq!(after.negotiated_display(),before.negotiated_display());
        assert_eq!(DesktopSettings::from_json_value(&after.to_json_value()).unwrap(),after);
        assert!(DesktopSettings::from_json_value(&serde_json::json!({"window_position":[1,2,3]})).is_err());
    }

    #[test]
    fn panel_preferences_json_round_trip_and_legacy_defaults() {
        let legacy_json = serde_json::json!({"window_mode": "windowed"});
        let legacy = DesktopSettings::from_json_value(&legacy_json).unwrap();
        assert_eq!(legacy.panel_mode, PanelMode::Fullscreen);
        assert_eq!(legacy.panel_size_percent, 30);
        assert_eq!(DesktopSettings::default().panel_mode, PanelMode::Fullscreen);

        for (mode, label) in [
            (PanelMode::Fullscreen, "fullscreen"),
            (PanelMode::Right, "right"),
            (PanelMode::Bottom, "bottom"),
        ] {
            let settings = DesktopSettings {
                panel_mode: mode,
                panel_size_percent: 45,
                ..legacy.clone()
            };
            let json = settings.to_json_value();
            assert_eq!(json["panel_mode"], label);
            assert_eq!(json["panel_size_percent"], 45);
            assert_eq!(DesktopSettings::from_json_value(&json).unwrap(), settings);
            assert!(!settings.reconnect_required_for(&legacy));
        }
        for invalid in [
            serde_json::json!({"panel_mode": "left"}),
            serde_json::json!({"panel_size_percent": 0}),
            serde_json::json!({"panel_size_percent": 101}),
        ] {
            assert!(DesktopSettings::from_json_value(&invalid).is_err());
        }
    }

    #[test]
    fn round_trip_persists_separately_as_json() {
        let path = temp_path("roundtrip");
        let mut s = DesktopSettings::default();
        s.display_width = 1280;
        s.display_height = 720;
        s.fps = 60;
        s.aspect_ratio = AspectRatio::R16x9;
        s.window_mode = WindowMode::Fullscreen;
        s.audio_backend = AudioBackend::Disabled;
        s.volume_percent = 55;
        s.log_level = crate::diagnostics::Level::Trace;
        s.auto_reconnect = false;
        s.audio_device = Some("USB DAC".into());
        s.microphone_device = Some(" USB Microphone ".into());
        save_settings(&path, &s).unwrap();
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded, s);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_missing_returns_default() {
        let path = temp_path("missing");
        let loaded = load_settings_or_default(&path).unwrap();
        assert_eq!(loaded, DesktopSettings::default());
    }

    #[test]
    fn invalid_settings_are_rejected() {
        let mut s = DesktopSettings::default();
        s.display_width = 10;
        assert!(s.validate().is_err());
        s = DesktopSettings::default();
        s.fps = 0;
        assert!(s.validate().is_err());
        s = DesktopSettings::default();
        s.volume_percent = 101;
        assert!(s.validate().is_err());
    }

    #[test]
    fn display_change_requires_reconnect() {
        let a = DesktopSettings::default();
        let mut b = a.clone();
        b.display_width = 1280;
        b.display_height = 720;
        let change = b.change_from(a.clone());
        assert!(change.display_changed);
        assert!(change.reconnect_required);
        let mut c = a.clone();
        c.volume_percent = 20;
        let change = c.change_from(a);
        assert!(!change.display_changed);
        assert!(!change.reconnect_required);
    }

    #[test]
    fn explicit_aspect_changes_advertised_raster_and_respects_bounds() {
        let mut s = DesktopSettings::default();
        s.aspect_ratio = AspectRatio::R16x9;
        let d = s.negotiated_display();
        assert_eq!((d.width, d.height), (800, 450));
        s.display_width = MAX_WIDTH;
        s.aspect_ratio = AspectRatio::R4x3;
        let d = s.negotiated_display();
        assert_eq!((d.width, d.height), (1440, 1080));
        s.display_width = MIN_WIDTH;
        let d = s.negotiated_display();
        assert_eq!((d.width, d.height), (320, 240));
        s.aspect_ratio = AspectRatio::Native;
        assert_eq!(s.negotiated_display().height, s.display_height);
    }

    #[test]
    fn explicit_ratios_always_negotiate_even_rasters() {
        for ratio in [AspectRatio::R4x3,AspectRatio::R16x9,AspectRatio::R16x10] {
            for width in [320,641,801,1023,1281,1920] {
                let settings = DesktopSettings {display_width:width,aspect_ratio:ratio,..DesktopSettings::default()};
                let d=settings.negotiated_display();
                assert_eq!((d.width%2,d.height%2),(0,0));
                assert!(d.width<=MAX_WIDTH && d.height<=MAX_HEIGHT);
            }
        }
    }

    #[test]
    fn manual_reconnect_permission_expires_or_is_consumed() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut p = ReconnectPolicy::default();
        assert!(p.invites_blocked(false, false, now));
        assert!(!p.invites_blocked(true, false, now));
        p.request(now);
        assert!(!p.invites_blocked(false, false, now));
        assert!(p.invites_blocked(false, true, now));
        assert!(p.invites_blocked(false, false, now));
        p.request(now);
        assert!(p.invites_blocked(false, false, now + Duration::from_secs(60)));
    }

    #[test]
    fn negotiated_display_builds_hid_descriptor() {
        let d = NegotiatedDisplay {
            width: 1280,
            height: 720,
            fps: 60,
            aspect_ratio: AspectRatio::R16x9,
        };
        let desc = d.hid_descriptor();
        assert!(!desc.is_empty());
        assert!(desc.windows(2).any(|w| w == 1280u16.to_le_bytes()));
        assert!(desc.windows(2).any(|w| w == 720u16.to_le_bytes()));
    }

    #[test]
    fn sanitized_clamps_values() {
        let s = DesktopSettings {
            display_width: 10,
            display_height: 5000,
            fps: 0,
            volume_percent: 200,
            window_width: 0,
            window_height: 0,
            audio_device: Some("  ".into()),
            ..DesktopSettings::default()
        }
        .sanitized();
        assert_eq!(s.display_width, MIN_WIDTH);
        assert_eq!(s.display_height, MAX_HEIGHT);
        assert_eq!(s.fps, 1);
        assert_eq!(s.volume_percent, 100);
        assert_eq!(s.window_width, 1);
        assert_eq!(s.window_height, 1);
        assert_eq!(s.audio_device, None);
    }

    #[test]
    fn config_dir_xdg_override_wins_on_all_platforms() {
        let get = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some(std::ffi::OsString::from("/xdg")),
            "APPDATA" => Some(std::ffi::OsString::from("C:/Users/me/AppData/Roaming")),
            "HOME" => Some(std::ffi::OsString::from("/home/me")),
            _ => None,
        };
        assert_eq!(config_dir_from_env(true, get).unwrap(), PathBuf::from("/xdg/catplay"));
        assert_eq!(config_dir_from_env(false, get).unwrap(), PathBuf::from("/xdg/catplay"));
    }

    #[test]
    fn config_dir_windows_uses_native_user_config_directory() {
        // No XDG / HOME-only guess on Windows: %APPDATA% (Roaming) is used.
        let get = |k: &str| match k {
            "APPDATA" => Some(std::ffi::OsString::from("C:\\Users\\me\\AppData\\Roaming")),
            "USERPROFILE" => Some(std::ffi::OsString::from("C:\\Users\\me")),
            _ => None,
        };
        let dir = config_dir_from_env(true, get).unwrap();
        assert_eq!(dir, PathBuf::from("C:\\Users\\me\\AppData\\Roaming").join("catplay"));
    }

    #[test]
    fn config_dir_windows_falls_back_to_userprofile_then_home() {
        let no_appdata = |k: &str| match k {
            "USERPROFILE" => Some(std::ffi::OsString::from("C:\\Users\\me")),
            _ => None,
        };
        assert_eq!(
            config_dir_from_env(true, no_appdata).unwrap(),
            PathBuf::from("C:\\Users\\me").join("AppData").join("Roaming").join("catplay")
        );
        let only_home = |k: &str| match k {
            "HOME" => Some(std::ffi::OsString::from("C:\\Users\\me")),
            _ => None,
        };
        assert_eq!(
            config_dir_from_env(true, only_home).unwrap(),
            PathBuf::from("C:\\Users\\me").join("AppData").join("Roaming").join("catplay")
        );
    }

    #[test]
    fn config_dir_windows_empty_values_are_skipped() {
        let get = |k: &str| match k {
            "XDG_CONFIG_HOME" | "APPDATA" | "USERPROFILE" | "HOME" => Some(std::ffi::OsString::new()),
            _ => None,
        };
        assert!(config_dir_from_env(true, get).is_none());
        assert!(config_dir_from_env(false, get).is_none());
    }

    #[test]
    fn config_dir_unix_uses_home_dot_config() {
        let get = |k: &str| match k {
            "HOME" => Some(std::ffi::OsString::from("/home/me")),
            _ => None,
        };
        assert_eq!(config_dir_from_env(false, get).unwrap(), PathBuf::from("/home/me/.config/catplay"));
    }

    #[test]
    fn dir_facts_secure_policy() {
        let ok = DirFacts { is_symlink: false, is_dir: true, uid: Some(1000), mode: Some(0o755) };
        assert!(dir_facts_secure(&ok, 1000));
        // symlink or non-directory rejected
        assert!(!dir_facts_secure(&DirFacts { is_symlink: true, ..ok }, 1000));
        assert!(!dir_facts_secure(&DirFacts { is_dir: false, ..ok }, 1000));
        // owned by someone else (e.g. elevated root receiver + user dir) rejected
        assert!(!dir_facts_secure(&ok, 0));
        assert!(!dir_facts_secure(&DirFacts { uid: Some(0), ..ok }, 1000));
        // group/world-writable rejected
        assert!(!dir_facts_secure(&DirFacts { mode: Some(0o777), ..ok }, 1000));
        assert!(!dir_facts_secure(&DirFacts { mode: Some(0o757), ..ok }, 1000));
        assert!(!dir_facts_secure(&DirFacts { mode: Some(0o775), ..ok }, 1000));
        // no uid/mode info (Windows) still requires real non-symlink dir
        let win = DirFacts { is_symlink: false, is_dir: true, uid: None, mode: None };
        assert!(dir_facts_secure(&win, 0));
    }

    fn test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("catplay-atomic-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_creates_missing_parent_dirs_and_roundtrips() {
        let root = test_dir("parents");
        let dir = root.join("nested").join("catplay");
        let path = dir.join(SETTINGS_FILE_NAME);
        let mut s = DesktopSettings::default();
        s.display_width = 1280;
        s.display_height = 720;
        save_settings(&path, &s).unwrap();
        assert_eq!(load_settings(&path).unwrap(), s);
        // no temp siblings left behind
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_replaces_invalid_prior_content_atomically() {
        let dir = test_dir("replace");
        let path = dir.join(SETTINGS_FILE_NAME);
        fs::write(&path, b"not json at all").unwrap();
        let s = DesktopSettings::default();
        save_settings(&path, &s).unwrap();
        assert_eq!(load_settings(&path).unwrap(), s);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    mod symlink_safety {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn rejects_writable_ancestor_even_when_final_directory_is_secure() {
            use std::os::unix::fs::PermissionsExt;
            let root = test_dir("unsafe-ancestor");
            let inner = root.join("secure");
            fs::create_dir(&inner).unwrap();
            fs::set_permissions(&inner, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(save_settings(&inner.join(SETTINGS_FILE_NAME), &DesktopSettings::default()).is_err());
            assert!(fs::read_dir(&inner).unwrap().next().is_none());
            let missing = root.join("missing").join(SETTINGS_FILE_NAME);
            assert!(save_settings(&missing, &DesktopSettings::default()).is_err());
            assert!(!root.join("missing").exists());
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn rejects_parent_traversal_before_creating_components() {
            let root = test_dir("parent-traversal");
            let path = root.join("missing").join("..").join(SETTINGS_FILE_NAME);
            assert!(save_settings(&path, &DesktopSettings::default()).is_err());
            assert!(fs::read_dir(&root).unwrap().next().is_none());
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn predictable_legacy_tmp_symlink_cannot_redirect_writes() {
            let dir = test_dir("legacy-tmp");
            let victim = dir.join("victim.txt");
            fs::write(&victim, b"original").unwrap();
            let path = dir.join(SETTINGS_FILE_NAME);
            // Attacker pre-places a symlink at the OLD predictable tmp name.
            let legacy_tmp = path.with_extension("json.tmp");
            symlink(&victim, &legacy_tmp).unwrap();
            save_settings(&path, &DesktopSettings::default()).unwrap();
            assert_eq!(fs::read(&victim).unwrap(), b"original", "arbitrary symlink target must not be overwritten");
            assert!(fs::symlink_metadata(&legacy_tmp).unwrap().file_type().is_symlink(), "pre-existing tmp symlink untouched");
            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn destination_symlink_is_replaced_not_followed() {
            let dir = test_dir("dest-symlink");
            let victim = dir.join("victim.txt");
            fs::write(&victim, b"original").unwrap();
            let path = dir.join(SETTINGS_FILE_NAME);
            symlink(&victim, &path).unwrap(); // settings file itself is a symlink to victim
            save_settings(&path, &DesktopSettings::default()).unwrap();
            assert_eq!(fs::read(&victim).unwrap(), b"original", "symlink target must not be written through");
            let md = fs::symlink_metadata(&path).unwrap();
            assert!(!md.file_type().is_symlink(), "symlink replaced by a regular file");
            assert!(load_settings(&path).is_ok());
            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn symlinked_parent_directory_is_refused() {
            let base = test_dir("parent-symlink");
            let real = base.join("real");
            fs::create_dir_all(&real).unwrap();
            let link = base.join("link");
            symlink(&real, &link).unwrap();
            let path = link.join(SETTINGS_FILE_NAME);
            let err = save_settings(&path, &DesktopSettings::default()).unwrap_err();
            // nothing written through the symlinked directory
            assert!(fs::read_dir(&real).unwrap().next().is_none(), "no writes through symlinked parent");
            match err {
                SettingsError::Io(_) => {}
                other => panic!("expected I/O error, got {other:?}"),
            }
            let _ = fs::remove_dir_all(&base);
        }

        #[test]
        fn temp_creation_is_exclusive_never_follows_symlinks() {
            let dir = test_dir("exclusive");
            let victim = dir.join("victim.txt");
            fs::write(&victim, b"original").unwrap();
            // Saturate plausible temp names with symlinks to a victim; saving
            // must still never write through any of them.
            for seq in 0..8u64 {
                let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
                let pid = std::process::id();
                let tmp = dir.join(format!(".{SETTINGS_FILE_NAME}.{pid}.{nanos}.{seq}.tmp"));
                symlink(&victim, &tmp).unwrap();
            }
            save_settings(&dir.join(SETTINGS_FILE_NAME), &DesktopSettings::default()).unwrap();
            assert_eq!(fs::read(&victim).unwrap(), b"original");
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod hevc_preference_tests {
    use super::*;
    #[test]
    fn hevc_defaults_on_and_opt_out_round_trips() {
        assert!(DesktopSettings::default().allow_hevc);
        assert!(DesktopSettings::from_json_value(&serde_json::json!({})).unwrap().allow_hevc);
        let s = DesktopSettings { allow_hevc: false, ..DesktopSettings::default() };
        assert!(!DesktopSettings::from_json_value(&s.to_json_value()).unwrap().allow_hevc);
        assert!(DesktopSettings::from_json_value(&serde_json::json!({"allow_hevc":"false"})).is_err());
    }
}
