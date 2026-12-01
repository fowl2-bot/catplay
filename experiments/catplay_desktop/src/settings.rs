//! Persistent desktop receiver settings and display negotiation.
//!
//! Settings are persisted separately from secrets. Resolution negotiation
//! updates the actual advertised display/HID geometry; window resizing alone is
//! insufficient. Changes that require a new CarPlay session are surfaced as
//! explicit reconnect-required state.

use std::{
    fs,
    io,
    path::{Path, PathBuf},
};

pub const SETTINGS_FILE_NAME: &str = "desktop-settings.json";
pub const DEFAULT_WIDTH: u16 = 800;
pub const DEFAULT_HEIGHT: u16 = 480;
pub const DEFAULT_FPS: u16 = 30;
pub const MAX_WIDTH: u16 = 1920;
pub const MAX_HEIGHT: u16 = 1080;
pub const MIN_WIDTH: u16 = 320;
pub const MIN_HEIGHT: u16 = 240;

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
    Disabled,
}

impl AudioBackend {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::SystemDefault => "system-default",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "system-default" | "system_default" | "default" => Some(Self::SystemDefault),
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSettings {
    pub display_width: u16,
    pub display_height: u16,
    pub fps: u16,
    pub aspect_ratio: AspectRatio,
    pub window_mode: WindowMode,
    pub window_width: u32,
    pub window_height: u32,
    pub audio_backend: AudioBackend,
    pub audio_device: Option<String>,
    pub volume_percent: u8,
    pub trace_enabled: bool,
    pub auto_reconnect: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            display_width: DEFAULT_WIDTH,
            display_height: DEFAULT_HEIGHT,
            fps: DEFAULT_FPS,
            aspect_ratio: AspectRatio::Auto,
            window_mode: WindowMode::Windowed,
            window_width: 1280,
            window_height: 720,
            audio_backend: AudioBackend::Auto,
            audio_device: None,
            volume_percent: 100,
            trace_enabled: false,
            auto_reconnect: true,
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
        if self.window_width < 1 || self.window_height < 1 {
            return Err(SettingsError::Invalid("window size must be positive".into()));
        }
        if self.volume_percent > 100 {
            return Err(SettingsError::Invalid(format!(
                "volume_percent {} out of range 0..=100",
                self.volume_percent
            )));
        }
        if let Some(device) = &self.audio_device {
            if device.trim().is_empty() {
                return Err(SettingsError::Invalid("audio_device must not be empty when set".into()));
            }
            if device.len() > 256 {
                return Err(SettingsError::Invalid("audio_device too long".into()));
            }
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.display_width = self.display_width.clamp(MIN_WIDTH, MAX_WIDTH);
        self.display_height = self.display_height.clamp(MIN_HEIGHT, MAX_HEIGHT);
        self.fps = self.fps.clamp(1, 120);
        self.volume_percent = self.volume_percent.min(100);
        self.window_width = self.window_width.max(1);
        self.window_height = self.window_height.max(1);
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
        NegotiatedDisplay {
            width: self.display_width,
            height: self.display_height,
            fps: self.fps,
            aspect_ratio: self.aspect_ratio,
        }
    }

    pub fn display_negotiation_changed(&self, other: &Self) -> bool {
        self.display_width != other.display_width
            || self.display_height != other.display_height
            || self.fps != other.fps
            || self.aspect_ratio != other.aspect_ratio
    }

    pub fn reconnect_required_for(&self, other: &Self) -> bool {
        self.display_negotiation_changed(other)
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
            "window_mode": self.window_mode.label(),
            "window_width": self.window_width,
            "window_height": self.window_height,
            "audio_backend": self.audio_backend.label(),
            "audio_device": self.audio_device,
            "volume_percent": self.volume_percent,
            "trace_enabled": self.trace_enabled,
            "auto_reconnect": self.auto_reconnect,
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
        if let Some(x) = obj.get("window_mode") {
            let raw = x.as_str().ok_or_else(|| SettingsError::Invalid("window_mode must be string".into()))?;
            s.window_mode = WindowMode::parse(raw).ok_or_else(|| SettingsError::Invalid(format!("unknown window_mode: {raw}")))?;
        }
        if let Some(x) = obj.get("window_width") { s.window_width = json_u32(x, "window_width")?; }
        if let Some(x) = obj.get("window_height") { s.window_height = json_u32(x, "window_height")?; }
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
        if let Some(x) = obj.get("volume_percent") { s.volume_percent = json_u8(x, "volume_percent")?; }
        if let Some(x) = obj.get("trace_enabled") { s.trace_enabled = json_bool(x, "trace_enabled")?; }
        if let Some(x) = obj.get("auto_reconnect") { s.auto_reconnect = json_bool(x, "auto_reconnect")?; }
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

pub fn default_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir).join("catplay"));
        }
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("catplay"))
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

pub fn save_settings(path: &Path, settings: &DesktopSettings) -> Result<(), SettingsError> {
    settings.validate()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_vec_pretty(&settings.to_json_value())?;
    json.push(b'\n');
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn settings_summary(settings: &DesktopSettings) -> String {
    format!(
        "display={}x{}@{} aspect={} window={} audio={} volume={} trace={} auto_reconnect={}",
        settings.display_width,
        settings.display_height,
        settings.fps,
        settings.aspect_ratio.label(),
        settings.window_mode.label(),
        settings.audio_backend.label(),
        settings.volume_percent,
        settings.trace_enabled,
        settings.auto_reconnect,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("catplay-desktop-{name}-{nanos}.json"))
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
        assert!(!s.trace_enabled);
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
        s.trace_enabled = true;
        s.auto_reconnect = false;
        s.audio_device = Some("USB DAC".into());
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
}
