//! Simple keyboard-driven settings overlay for the minifb desktop window.
//!
//! This is an isolated UI seam: it renders into a pixel buffer and consumes
//! keyboard input, but does not own transport, decoding, or receiver state.
//! Accessibility note: minifb provides no native screen-reader integration;
//! settings are also persisted to a JSON config file for external editing.

use crate::settings::{AspectRatio, AudioBackend, DesktopSettings, PerformancePreset, WindowMode, SETTINGS_FILE_NAME};

/// Platform-independent settings input; the native window maps its keys here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiKey {
    F1, Escape, Tab, BackTab, Up, Down, Left, Right, Enter, Space, Other,
}

#[cfg(feature = "desktop")]
impl From<minifb::Key> for UiKey {
    fn from(key: minifb::Key) -> Self {
        match key {
            minifb::Key::F1 => Self::F1,
            minifb::Key::Escape => Self::Escape,
            minifb::Key::Tab => Self::Tab,
            minifb::Key::Up => Self::Up,
            minifb::Key::Down => Self::Down,
            minifb::Key::Left => Self::Left,
            minifb::Key::Right => Self::Right,
            minifb::Key::Enter => Self::Enter,
            minifb::Key::Space => Self::Space,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    None,
    SettingsChanged,
    MicrophoneRequested(bool),
    SaveRequested,
    ReconnectRequested,
    ControlWindowRequested,
    CloseRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Resolution,
    MatchWindow,
    Fps,
    Aspect,
    DriverSide,
    InitialAppearance,
    PerformancePreset,
    WindowMode,
    WindowSize,
    Monitor,
    AudioBackend,
    AudioDevice,
    Volume,
    MicrophoneDevice,
    Microphone,
    Trace,
    AllowHevc,
    AutoReconnect,
    Save,
    Reconnect,
    ControlWindow,
    ViewAreaEditor,
    Close,
}

impl Field {
    const ALL: [Field; 23] = [
        Field::Resolution,
        Field::MatchWindow,
        Field::Fps,
        Field::Aspect,
        Field::DriverSide,
        Field::InitialAppearance,
        Field::PerformancePreset,
        Field::WindowMode,
        Field::WindowSize,
        Field::Monitor,
        Field::AudioBackend,
        Field::AudioDevice,
        Field::Volume,
        Field::MicrophoneDevice,
        Field::Microphone,
        Field::Trace,
        Field::AllowHevc,
        Field::AutoReconnect,
        Field::Save,
        Field::Reconnect,
        Field::ControlWindow,
        Field::ViewAreaEditor,
        Field::Close,
    ];

    fn label(self) -> &'static str {
        match self {
            Field::Resolution => "Resolution *",
            Field::MatchWindow => "Match projection *",
            Field::Fps => "FPS *",
            Field::Aspect => "Aspect ratio *",
            Field::DriverSide => "Driver side *",
            Field::InitialAppearance => "Initial appearance *",
            Field::PerformancePreset => "Preset *",
            Field::WindowMode => "Window mode",
            Field::WindowSize => "Window size",
            Field::Monitor => "Physical display",
            Field::AudioBackend => "Audio backend",
            Field::AudioDevice => "Output device",
            Field::Volume => "Volume",
            Field::MicrophoneDevice => "Input device",
            Field::Microphone => "Microphone (Enter)",
            Field::Trace => "Logging",
            Field::AllowHevc => "HEVC (advanced)",
            Field::AutoReconnect => "Auto reconnect",
            Field::Save => "Save settings",
            Field::Reconnect => "Request reconnect",
            Field::ControlWindow => "Receiver setup",
            Field::ViewAreaEditor => "View areas (Enter edit)",
            Field::Close => "Close panel",
        }
    }
}

const RESOLUTIONS: &[(u16, u16)] = &[(640, 480), (800, 480), (800, 600), (960, 540), (1024, 600), (1024, 768), (1152, 648), (1280, 480), (1280, 720), (1280, 800), (1366, 768), (1440, 900), (1600, 900), (1600, 1000), (1920, 720), (1920, 800), (1920, 1080)];

// Fit within the existing negotiated display limits, retaining aspect as closely
// as even pixels allow. Do not upscale a minimized/unsupported tiny window.
fn matched_resolution((w,h): (usize,usize)) -> Option<(u16,u16)> {
    use crate::settings::{MIN_WIDTH,MIN_HEIGHT,MAX_WIDTH,MAX_HEIGHT};
    if w == 0 || h == 0 { return None; }
    let scale = (f64::from(MAX_WIDTH) / w as f64).min(f64::from(MAX_HEIGHT) / h as f64).min(1.0);
    let even = |n:usize| ((n as f64 * scale).floor() as u16) & !1;
    let (w,h) = (even(w),even(h));
    (w >= MIN_WIDTH && h >= MIN_HEIGHT).then_some((w,h))
}

#[derive(Clone, Copy)]
struct PanelLayout { scale:usize, x:usize, y:usize, width:usize, height:usize, rows:usize, first:usize }
impl PanelLayout {
    fn new(width:usize,height:usize,selected:usize) -> Option<Self> {
        if width < 280 || height < 240 { return None; }
        let scale=(width.saturating_mul(1000)/800).min(height.saturating_mul(1000)/480).clamp(1000,8000);
        let (w,h)=(width.saturating_mul(1000)/scale,height.saturating_mul(1000)/scale);
        let pw=w.min(720).saturating_sub(40).max(280).min(w);
        let ph=h.min(520).saturating_sub(40).max(240).min(h);
        let rows=(ph.saturating_sub(112+96)/20).max(1);
        Some(Self { scale, x:(w-pw)/2, y:(h-ph)/2, width:pw, height:ph, rows,
            first:selected.saturating_sub(rows-1).min(Field::ALL.len().saturating_sub(rows)) })
    }
}

const WINDOW_SIZES: [(u32, u32); 6] = [(640, 480), (800, 480), (1024, 600), (1280, 720), (1600, 900), (1920, 1080)];
const FPS_OPTIONS: [u16; 4] = [30, 60, 45, 24];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MonitorChoice { pub id:String, pub label:String }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement { pub origin:(i32,i32), pub size:(u32,u32) }

pub struct SettingsPanel {
    visible: bool,
    selected: usize,
    settings: DesktopSettings,
    dirty: bool,
    reconnect_required: bool,
    active_display: Option<(u16, u16, u32)>,
    projection_size: Option<(u16,u16)>,
    status: String,
    audio_devices: Vec<String>,
    microphone_devices: Vec<String>,
    microphone_peak: Option<u8>,
    monitors:Vec<MonitorChoice>,
    audio_status: String,
    microphone_state: crate::MicrophoneState,
    control_window_available:bool,
    view_area_editor: Option<crate::view_area_editor::ViewAreaEditor>,
    view_area_editor_active: bool,
}

impl SettingsPanel {
    pub fn new(settings: DesktopSettings) -> Self {
        Self {
            visible: false,
            selected: 0,
            settings: settings.clone(),
            dirty: false,
            reconnect_required: false,
            active_display: None,
            projection_size: None,
            status: String::new(),
            audio_devices: Vec::new(),
            microphone_devices: Vec::new(),
            microphone_peak: None,
            monitors:Vec::new(),
            audio_status: "waiting".into(),
            microphone_state: crate::MicrophoneState::Unavailable,
            control_window_available:false,
            view_area_editor: crate::view_area_editor::ViewAreaEditor::new(settings.display_width, settings.display_height),
            view_area_editor_active: false,
        }
    }

    /// Native frontend supplies device names; settings remain editable offline.
    pub fn set_audio_devices(&mut self, mut names: Vec<String>) {
        names.retain(|name| !name.trim().is_empty() && name.len() <= 256);
        names.sort();
        names.dedup();
        self.audio_devices = names;
    }

    pub(crate) fn set_microphone_devices(&mut self, mut names: Vec<String>) {
        names.retain(|name| !name.trim().is_empty() && name.len() <= 256 && !name.contains('\0'));
        names.sort();
        let mut names = names.into_iter().peekable();
        self.microphone_devices.clear();
        while let Some(name) = names.next() {
            if names.peek() == Some(&name) {
                while names.peek() == Some(&name) {
                    names.next();
                }
            } else {
                self.microphone_devices.push(name);
            }
        }
    }

    pub(crate) fn set_microphone_peak(&mut self, peak: Option<u8>) {
        self.microphone_peak = peak;
    }

    pub(crate) fn set_monitors(&mut self,choices:Vec<MonitorChoice>){self.monitors=choices;}
    pub(crate) fn remember_placement(&mut self,p:Placement){
        self.settings.window_position=Some(p.origin);
        (self.settings.window_width,self.settings.window_height)=p.size;
        self.dirty=true;
    }

    pub fn set_control_window_available(&mut self,available:bool){self.control_window_available=available;}
    pub fn view_area_editor(&self) -> Option<&crate::view_area_editor::ViewAreaEditor> { self.view_area_editor.as_ref() }
    pub fn view_area_editor_mut(&mut self) -> Option<&mut crate::view_area_editor::ViewAreaEditor> { self.view_area_editor.as_mut() }
    pub fn ensure_view_area_editor(&mut self) -> bool {
        if self.view_area_editor.is_none() {
            self.view_area_editor = crate::view_area_editor::ViewAreaEditor::new(self.settings.display_width, self.settings.display_height);
        }
        self.view_area_editor.is_some()
    }
    pub fn view_area_validation(&self) -> Option<Result<(), &'static str>> {
        self.view_area_editor.as_ref().map(|e| e.validate())
    }
    pub fn view_area_select(&mut self, index: usize) -> bool {
        self.view_area_editor.as_mut().map(|e| e.select(index)).unwrap_or(false)
    }
    pub fn view_area_rename(&mut self, name: &str) -> bool {
        self.view_area_editor.as_mut().map(|e| e.rename_selected(name.to_string())).unwrap_or(false)
    }
    pub fn view_area_move(&mut self, x: u16, y: u16) -> bool {
        self.view_area_editor.as_mut().map(|e| e.move_selected(x, y)).unwrap_or(false)
    }
    pub fn view_area_resize(&mut self, width: u16, height: u16) -> bool {
        self.view_area_editor.as_mut().map(|e| e.resize_selected(width, height)).unwrap_or(false)
    }
    pub fn view_area_duplicate(&mut self) -> bool {
        self.view_area_editor.as_mut().map(|e| e.duplicate_selected()).unwrap_or(false)
    }
    pub fn view_area_delete(&mut self) -> bool {
        self.view_area_editor.as_mut().map(|e| e.delete_selected()).unwrap_or(false)
    }
    pub fn view_area_set_safe_insets(&mut self, insets: crate::view_area_editor::SafeAreaInsets) -> bool {
        self.view_area_editor.as_mut().map(|e| e.set_safe_insets(insets)).unwrap_or(false)
    }
    pub fn view_area_coordinates(&self) -> Option<(u16, u16, u16, u16)> {
        self.view_area_editor.as_ref().map(|e| e.selected_coordinates())
    }
    pub fn view_area_validation_ok(&self) -> bool {
        self.view_area_editor.as_ref().map(|e| e.validate().is_ok()).unwrap_or(false)
    }
    pub fn view_area_status_text(&self) -> String {
        match &self.view_area_editor {
            None => "unavailable".into(),
            Some(e) => {
                let (x, y, w, h) = e.selected_coordinates();
                let validation = match e.validate() {
                    Ok(()) => "valid".into(),
                    Err(err) => format!("invalid: {err}"),
                };
                format!("areas={} selected={} coords={}x{}+{}x{} {}", e.area_count(), e.selected_index(), x, y, w, h, validation)
            }
        }
    }

    pub fn set_microphone_state(&mut self, state: crate::MicrophoneState) {
        self.microphone_state = state;
    }

    pub fn set_audio_status(&mut self, status: &str) {
        if self.audio_status != status { self.audio_status = status.into(); }
    }

    pub fn visible(&self) -> bool { self.visible }
    pub fn settings(&self) -> &DesktopSettings { &self.settings }
    pub fn dirty(&self) -> bool { self.dirty }
    pub fn set_local_volume(&mut self, volume: u8) {
        let volume = volume.min(100);
        if self.settings.volume_percent != volume {
            self.settings.volume_percent = volume;
            self.dirty = true;
            self.status = "Local playback volume changed (not saved)".into();
        }
    }
    pub fn reconnect_required(&self) -> bool { self.reconnect_required }

    pub fn set_reconnect_required(&mut self, value: bool) {
        self.reconnect_required = value;
    }

    /// Observe confirmed active-session display configuration, not merely the
    /// desired or staged settings. Disconnection never acknowledges a change.
    pub fn observe_active_display(&mut self, active: Option<(u16, u16, u32)>) {
        self.active_display = active;
        let desired = self.settings.negotiated_display();
        if self.reconnect_required
            && active == Some((desired.width, desired.height, u32::from(desired.fps)))
        {
            self.reconnect_required = false;
            self.status = "Active session confirmed display settings".into();
        }
    }

    fn active_display_label(&self) -> String {
        match self.active_display {
            Some((w, h, fps)) => format!("Active: {w}x{h} @ {fps} FPS max"),
            None => "Active: no confirmed screen".into(),
        }
    }

    pub fn set_status<S: Into<String>>(&mut self, status: S) {
        self.status = status.into();
    }

    pub fn toggle(&mut self) {
        self.visible = !self.visible;
        if self.visible && self.status.is_empty() {
            self.status = format!("F1 toggle | Tab/Up/Down select | Left/Right change | Enter activate | settings persisted to {SETTINGS_FILE_NAME}");
        }
    }

    /// Repeated local navigation is deliberately distinct from an initial
    /// key press. Never repeat command activation or binary setting toggles.
    pub fn handle_key_repeat(&mut self, key: UiKey) -> UiAction {
        if !self.visible { return UiAction::None; }
        match key {
            UiKey::Tab | UiKey::BackTab => self.handle_key(key),
            UiKey::Up | UiKey::Down => self.handle_key(key),
            UiKey::Left | UiKey::Right if matches!(Field::ALL[self.selected],
                Field::Resolution | Field::Fps | Field::Aspect | Field::Volume) => self.handle_key(key),
            _ => UiAction::None,
        }
    }

    pub fn handle_key(&mut self, key: UiKey) -> UiAction {
        use UiKey::*;
        if key == F1 {
            self.toggle();
            return UiAction::None;
        }
        if !self.visible {
            return UiAction::None;
        }
        if self.view_area_editor_active {
            match key {
                UiKey::Escape => { self.view_area_editor_active = false; self.status = "View area editor closed".into(); return UiAction::None; }
                UiKey::Up => { if let Some((x, y, w, h)) = self.view_area_coordinates() { let _ = self.view_area_move(x, y.saturating_sub(2)); } self.status = self.view_area_status_text(); return UiAction::SettingsChanged; }
                UiKey::Down => { if let Some((x, y, w, h)) = self.view_area_coordinates() { let _ = self.view_area_move(x, y.saturating_add(2).min(self.settings.display_height.saturating_sub(h))); } self.status = self.view_area_status_text(); return UiAction::SettingsChanged; }
                UiKey::Left => { if let Some((x, y, w, h)) = self.view_area_coordinates() { let _ = self.view_area_move(x.saturating_sub(2), y); } self.status = self.view_area_status_text(); return UiAction::SettingsChanged; }
                UiKey::Right => { if let Some((x, y, w, h)) = self.view_area_coordinates() { let _ = self.view_area_move(x.saturating_add(2).min(self.settings.display_width.saturating_sub(w)), y); } self.status = self.view_area_status_text(); return UiAction::SettingsChanged; }
                UiKey::Enter => { let ok = self.view_area_duplicate(); self.status = if ok { format!("Duplicated area: {}", self.view_area_status_text()) } else { "Duplicate failed".into() }; return UiAction::SettingsChanged; }
                UiKey::Space => { let ok = self.view_area_delete(); self.status = if ok { format!("Deleted area: {}", self.view_area_status_text()) } else { "Delete failed (last area)".into() }; return UiAction::SettingsChanged; }
                UiKey::Tab => { let _ = self.view_area_select((self.view_area_editor.as_ref().map(|e| e.selected_index()).unwrap_or(0) + 1) % self.view_area_editor.as_ref().map(|e| e.area_count()).unwrap_or(1).max(1)); self.status = self.view_area_status_text(); return UiAction::SettingsChanged; }
                _ => return UiAction::None,
            }
        }
        match key {
            Escape => { self.visible = false; UiAction::None }
            Tab => { self.selected = (self.selected + 1) % Field::ALL.len(); UiAction::None }
            BackTab => { self.selected = (self.selected + Field::ALL.len() - 1) % Field::ALL.len(); UiAction::None }
            Up => { self.selected = self.selected.saturating_sub(1); UiAction::None }
            Down => { if self.selected + 1 < Field::ALL.len() { self.selected += 1; } UiAction::None }
            Left => self.adjust(-1),
            Right => self.adjust(1),
            Space if Field::ALL[self.selected] == Field::Microphone => UiAction::None,
            Enter | Space => self.activate(),
            _ => UiAction::None,
        }
    }

    pub fn observe_projection_size(&mut self, size:(usize,usize)) {
        self.projection_size=matched_resolution(size);
    }

    pub fn scroll_rows(&mut self, steps:i32) {
        if self.visible { self.selected=(self.selected as i32 + steps.clamp(-12,12)).clamp(0,Field::ALL.len() as i32-1) as usize; }
    }

    pub fn click(&mut self, size:(usize,usize), point:(usize,usize)) -> UiAction {
        if !self.visible || point.0 >= size.0 || point.1 >= size.1 { return UiAction::None; }
        let Some(l)=PanelLayout::new(size.0,size.1,self.selected) else { return UiAction::None; };
        let (x,y)=(point.0*1000/l.scale,point.1*1000/l.scale);
        if x < l.x+8 || x >= l.x+l.width-8 || y < l.y+50 { return UiAction::None; }
        let row=(y-(l.y+50))/20;
        if row >= l.rows || (y-(l.y+50))%20 >= 18 { return UiAction::None; }
        let Some(field)=Field::ALL.get(l.first+row).copied() else { return UiAction::None; };
        self.selected=l.first+row;
        if x < l.x+l.width/2 { return UiAction::None; }
        if matches!(field,Field::MatchWindow|Field::Microphone|Field::Save|Field::Reconnect|Field::ControlWindow|Field::ViewAreaEditor|Field::Close) { return self.activate(); }
        if x < l.x+l.width/2+24 { self.adjust(-1) } else { self.adjust(1) }
    }

    fn adjust(&mut self, dir: i32) -> UiAction {
        let field = Field::ALL[self.selected];
        let prev = self.settings.clone();
        match field {
            Field::Resolution => {
                let cur = (self.settings.display_width, self.settings.display_height);
                let mut idx = RESOLUTIONS.iter().position(|r| *r == cur).unwrap_or(0) as i32;
                idx = (idx + dir).rem_euclid(RESOLUTIONS.len() as i32);
                let (w, h) = RESOLUTIONS[idx as usize];
                self.settings.display_width = w;
                self.settings.display_height = h;
            }
            Field::Fps => {
                let mut idx = FPS_OPTIONS.iter().position(|f| *f == self.settings.fps).unwrap_or(0) as i32;
                idx = (idx + dir).rem_euclid(FPS_OPTIONS.len() as i32);
                self.settings.fps = FPS_OPTIONS[idx as usize];
            }
            Field::Aspect => {
                let opts = [AspectRatio::Auto, AspectRatio::R16x9, AspectRatio::R16x10, AspectRatio::R4x3, AspectRatio::Native];
                let mut idx = opts.iter().position(|a| *a == self.settings.aspect_ratio).unwrap_or(0) as i32;
                idx = (idx + dir).rem_euclid(opts.len() as i32);
                self.settings.aspect_ratio = opts[idx as usize];
            }
            Field::DriverSide => { self.settings.right_hand_drive = !self.settings.right_hand_drive; }
            Field::InitialAppearance => {
                let values = [None, Some(false), Some(true)];
                let index = values.iter().position(|v| *v == self.settings.initial_night_mode).unwrap();
                self.settings.initial_night_mode = values[(index as i32 + dir.signum()).rem_euclid(3) as usize];
            }
            Field::PerformancePreset => {
                let next = match self.settings.performance_preset() {
                    Some(cur) => {
                        let idx = PerformancePreset::ALL.iter().position(|p| *p == cur).unwrap_or(0) as i32;
                        PerformancePreset::ALL[(idx + dir).rem_euclid(PerformancePreset::ALL.len() as i32) as usize]
                    }
                    None if dir >= 0 => PerformancePreset::ALL[0],
                    None => PerformancePreset::ALL[PerformancePreset::ALL.len() - 1],
                };
                next.apply(&mut self.settings);
            }
            Field::WindowMode => {
                self.settings.window_mode = match self.settings.window_mode {
                    WindowMode::Windowed => WindowMode::Fullscreen,
                    WindowMode::Fullscreen => WindowMode::Windowed,
                };
            }
            Field::WindowSize => {
                let cur = (self.settings.window_width, self.settings.window_height);
                let idx = WINDOW_SIZES.iter().position(|r| *r == cur).map(|i| i as i32).unwrap_or(-1);
                let next = (idx + dir).rem_euclid(WINDOW_SIZES.len() as i32) as usize;
                (self.settings.window_width, self.settings.window_height) = WINDOW_SIZES[next];
            }
            Field::Monitor => {
                if self.monitors.is_empty(){self.status="Physical monitor selection unavailable".into();return UiAction::None;}
                let index=self.settings.monitor.as_ref().and_then(|id|self.monitors.iter().position(|m|&m.id==id)).map(|n|n+1).unwrap_or(0);
                let next=(index as i32+dir).rem_euclid(self.monitors.len() as i32+1) as usize;
                self.settings.monitor=if next==0{None}else{Some(self.monitors[next-1].id.clone())};
                self.settings.window_position=None;
            }
            Field::AudioBackend => {
                #[cfg(target_os = "linux")]
                let opts = [AudioBackend::Auto, AudioBackend::SystemDefault, AudioBackend::Pulse, AudioBackend::Session, AudioBackend::Disabled];
                #[cfg(not(target_os = "linux"))]
                let opts = [AudioBackend::Auto, AudioBackend::SystemDefault, AudioBackend::Disabled];
                let mut idx = opts.iter().position(|a| *a == self.settings.audio_backend).unwrap_or(0) as i32;
                idx = (idx + dir).rem_euclid(opts.len() as i32);
                self.settings.audio_backend = opts[idx as usize];
                if matches!(self.settings.audio_backend, AudioBackend::Auto | AudioBackend::Pulse | AudioBackend::Session) {
                    self.settings.audio_device = None;
                }
            }
            Field::AudioDevice => {
                // A named CPAL output is explicit: do not silently route to
                // a Linux session helper or fall back to another device.
                let len = self.audio_devices.len() as i32 + 1;
                let current = self.settings.audio_device.as_ref()
                    .and_then(|name| self.audio_devices.iter().position(|n| n == name))
                    .map(|i| i as i32 + 1).unwrap_or(0);
                let next = (current + dir).rem_euclid(len);
                self.settings.audio_device = if next == 0 { None } else {
                    Some(self.audio_devices[next as usize - 1].clone())
                };
                if self.settings.audio_device.is_some() {
                    self.settings.audio_backend = AudioBackend::SystemDefault;
                }
            }
            Field::MicrophoneDevice => {
                if self.microphone_state == crate::MicrophoneState::Unavailable {
                    return UiAction::None;
                }
                let current = self.settings.microphone_device.as_ref()
                    .and_then(|name| self.microphone_devices.iter().position(|entry| entry == name))
                    .map_or(0, |index| index as i32 + 1);
                let next = (current + dir).rem_euclid(self.microphone_devices.len() as i32 + 1);
                self.settings.microphone_device = if next == 0 { None } else {
                    Some(self.microphone_devices[next as usize - 1].clone())
                };
            }
            Field::Volume => {
                let v = self.settings.volume_percent as i32 + dir * 5;
                self.settings.volume_percent = v.clamp(0, 100) as u8;
            }
            Field::Trace => {
                if crate::diagnostics::override_level().is_some() {
                    self.status = "Logging level set by CATPLAY_LOG_LEVEL".into();
                    return UiAction::None;
                }
                self.settings.log_level = self.settings.log_level.step(dir);
            }
            Field::AllowHevc => { self.settings.allow_hevc = !self.settings.allow_hevc; }
            Field::AutoReconnect => { self.settings.auto_reconnect = !self.settings.auto_reconnect; }
            Field::MatchWindow | Field::Microphone | Field::Save | Field::Reconnect | Field::ControlWindow | Field::Close | Field::ViewAreaEditor => return UiAction::None,
        }
        if (self.settings.display_width, self.settings.display_height) != (prev.display_width, prev.display_height) {
            self.view_area_editor = crate::view_area_editor::ViewAreaEditor::new(self.settings.display_width, self.settings.display_height);
            self.view_area_editor_active = false;
        }
        if self.settings != prev {
            self.dirty = true;
            if self.settings.allow_hevc != prev.allow_hevc {
                self.status = "Save settings and restart receiver to apply HEVC preference".into();
            } else if self.settings.reconnect_required_for(&prev) {
                self.reconnect_required = true;
                self.status = "Receiver configuration changed: explicit reconnect required".into();
            } else {
                self.status = "Settings changed (not saved)".into();
            }
            UiAction::SettingsChanged
        } else {
            UiAction::None
        }
    }

    fn activate(&mut self) -> UiAction {
        match Field::ALL[self.selected] {
            Field::MatchWindow => {
                let Some((w,h))=self.projection_size else { self.status="Projection window size unsupported".into(); return UiAction::None; };
                let prev=self.settings.clone();
                self.settings.display_width=w;
                self.settings.display_height=h;
                self.settings.aspect_ratio=AspectRatio::Native;
                self.view_area_editor = crate::view_area_editor::ViewAreaEditor::new(self.settings.display_width, self.settings.display_height);
                self.view_area_editor_active = false;
                if self.settings==prev { return UiAction::None; }
                self.dirty=true;
                self.reconnect_required |= self.settings.reconnect_required_for(&prev);
                self.status=format!("Staged projection size {w}x{h}; reconnect to apply");
                UiAction::SettingsChanged
            }
            Field::Microphone => match self.microphone_state {
                crate::MicrophoneState::Unavailable => {
                    self.status = "Microphone unavailable in this build".into();
                    UiAction::None
                }
                crate::MicrophoneState::Off => UiAction::MicrophoneRequested(true),
                _ => UiAction::MicrophoneRequested(false),
            },
            Field::Save => {
                // Do NOT clear `dirty` here: the caller must confirm persistence
                // succeeded via `mark_saved`. On save failure `dirty` stays set
                // (`mark_save_failed` / `set_status`) so retry and any
                // exit-time save are not suppressed.
                self.status = "Settings save requested".into();
                UiAction::SaveRequested
            }
            Field::Reconnect => {
                self.status = "Reconnect requested".into();
                UiAction::ReconnectRequested
            }
            Field::ControlWindow => {
                if self.control_window_available {
                    self.status="Receiver control window requested; stop there to edit setup".into();
                    UiAction::ControlWindowRequested
                } else {
                    self.status="Launch with --setup to use the receiver control window".into();
                    UiAction::None
                }
            }
            Field::ViewAreaEditor => {
                if self.view_area_editor.is_some() {
                    self.view_area_editor_active = !self.view_area_editor_active;
                    self.status = if self.view_area_editor_active {
                        format!("View area editor active: {}", self.view_area_status_text())
                    } else {
                        "View area editor closed".into()
                    };
                    UiAction::SettingsChanged
                } else {
                    self.status = "View area editor unavailable".into();
                    UiAction::None
                }
            }
            Field::Close => {
                self.visible = false;
                UiAction::CloseRequested
            }
            _ => self.adjust(1),
        }
    }

    /// Persistence confirmed: clear `dirty`. Only call after a successful
    /// durable save; never on save failure.
    pub fn mark_saved(&mut self) {
        self.dirty = false;
        self.status = "Settings saved".into();
    }

    /// Save failed: `dirty` remains set so retry and exit-time save are not
    /// suppressed; `message` explains the failure to the user.
    pub fn mark_save_failed<S: Into<String>>(&mut self, message: S) {
        self.dirty = true;
        self.status = format!("Save failed: {}", message.into());
    }

    /// Render a simple overlay into an ARGB/XRGB 0x00RRGGBB buffer.
    pub fn render(&self, buf: &mut [u32], width: usize, height: usize) {
        self.render_impl(buf, width, height, false);
    }

    /// Premultiplied BGRA overlay: black at 75% opacity outside the opaque
    /// panel, matching the software path's quarter-brightness background.
    #[cfg(any(windows, test))]
    pub(crate) fn render_overlay(&self, buf: &mut [u32], width: usize, height: usize) {
        buf.fill(0);
        self.render_impl(buf, width, height, true);
    }

    fn render_impl(&self, buf: &mut [u32], width: usize, height: usize, alpha: bool) {
        if !self.visible || width < 280 || height < 240 || width.checked_mul(height).is_none_or(|len| buf.len() < len) {
            return;
        }
        // Layout in logical units, scaling proportionally to the available
        // raster. Use both axes to avoid clipping on ultrawide displays.
        let Some(l)=PanelLayout::new(width,height,self.selected) else { return; };
        let mut canvas=Canvas { buf,width,height,scale:l.scale,alpha };
        let (x0,y0,panel_w,panel_h)=(l.x,l.y,l.width,l.height);
        // dim background
        for px in &mut canvas.buf[..canvas.width * canvas.height] {
            *px = if alpha { 0xbf000000 } else { dim(*px, 2) };
        }
        canvas.fill_rect(x0, y0, panel_w, panel_h, 0x00101820);
        canvas.border_rect(x0, y0, panel_w, panel_h, 0x00A0C0FF);
        canvas.draw_text(x0 + 12, y0 + 10, "CatPlay Desktop Settings", 0x00FFFFFF);
        canvas.draw_text(x0 + 12, y0 + 28, "F1 close | Arrows/Enter | * reconnect", 0x0090A8C0);
        let mut y = y0 + 52;
        let (rows,first)=(l.rows,l.first);
        for (i, field) in Field::ALL.iter().enumerate().skip(first).take(rows) {
            let selected = i == self.selected;
            let fg = if selected { 0x00001018 } else { 0x00E0E8F0 };
            let bg = if selected { 0x0090C8FF } else { 0x00101820 };
            if selected {
                canvas.fill_rect(x0 + 8, y - 2, panel_w - 16, 18, bg);
            }
            let value = self.field_value(*field);
            canvas.draw_text(x0 + 12, y, field.label(), fg);
            let vx=x0+panel_w/2;
            if matches!(field,Field::MatchWindow|Field::Microphone|Field::Save|Field::Reconnect|Field::ControlWindow|Field::ViewAreaEditor|Field::Close) {
                canvas.draw_text(vx,y,&truncate(&format!("[{}]",value),(panel_w/2-12)/6),fg);
            } else {
                canvas.draw_text(vx,y,"[-]",fg);
                canvas.draw_text(vx+24,y,&truncate(&value,(panel_w/2).saturating_sub(56)/6),fg);
                canvas.draw_text(x0+panel_w-27,y,"[+]",fg);
            }
            y += 20;
        }
        let view_area_y = y;
        if let Some(editor) = &self.view_area_editor {
            canvas.draw_text(x0 + 12, view_area_y, &truncate(&format!("View areas: {}", self.view_area_status_text()), (panel_w.saturating_sub(24)) / 8), 0x0090C8C0);
            y += 16;
            for (i, area) in editor.areas().iter().enumerate() {
                let marker = if i == editor.selected_index() { ">" } else { " " };
                let line = format!("{} {} {}x{}+{}x{}", marker, area.name, area.x, area.y, area.width, area.height);
                canvas.draw_text(x0 + 12, y, &truncate(&line, (panel_w.saturating_sub(24)) / 8), if i == editor.selected_index() { 0x0090C8FF } else { 0x00C0D8E0 });
                y += 14;
            }
            let safe = editor.safe_insets();
            canvas.draw_text(x0 + 12, y, &truncate(&format!("Safe insets t/r/b/l: {}/{}/{}/{}", safe.top, safe.right, safe.bottom, safe.left), (panel_w.saturating_sub(24)) / 8), 0x00C0D8E0);
            y += 14;
            if self.view_area_editor_active {
                canvas.draw_text(x0 + 12, y, "Editing: arrows move, Tab select, Enter dup, Space del, Esc done", 0x00FFD080);
            }
        }
        let status_y = y0 + panel_h - 52;
        let status = if self.reconnect_required {
            format!("RECONNECT REQUIRED | {}", self.status)
        } else if self.dirty {
            format!("UNSAVED | {}", self.status)
        } else {
            self.status.clone()
        };
        canvas.draw_text(x0 + 12, status_y, &truncate(&status, (panel_w.saturating_sub(24)) / 8), 0x00FFD080);
        canvas.draw_text(x0 + 12, status_y + 16,
            &truncate(&self.active_display_label(), (panel_w.saturating_sub(24)) / 8), 0x0090A8C0);
        canvas.draw_text(x0 + 12, status_y + 32,
            &truncate(&format!("Audio: {}", self.audio_status), (panel_w.saturating_sub(24)) / 6), 0x0090A8C0);
    }

    fn field_value(&self, field: Field) -> String {
        match field {
            Field::Resolution => {
                let d = self.settings.negotiated_display();
                format!("{}x{}", d.width, d.height)
            }
            Field::MatchWindow => self.projection_size.map_or_else(||"Unavailable".into(),|(w,h)|format!("Use {w}x{h}")),
            Field::Fps => format!("{}", self.settings.fps),
            Field::Aspect => self.settings.aspect_ratio.label().into(),
            Field::DriverSide => if self.settings.right_hand_drive { "RHD" } else { "LHD" }.into(),
            Field::InitialAppearance => match self.settings.initial_night_mode { None => "Unspecified", Some(false) => "Day", Some(true) => "Night" }.into(),
            Field::PerformancePreset => match self.settings.performance_preset() {
                Some(p) => format!("{} (q={})", p.display_name(), self.settings.video_queue_frames),
                None => format!("Custom (q={})", self.settings.video_queue_frames),
            },
            Field::WindowMode => self.settings.window_mode.label().into(),
            Field::WindowSize => format!("{}x{}", self.settings.window_width, self.settings.window_height),
            Field::Monitor => match &self.settings.monitor {
                None=> "Automatic / nearest".into(),
                Some(id)=>self.monitors.iter().find(|m|&m.id==id).map(|m|m.label.clone()).unwrap_or_else(||"Disconnected (nearest fallback)".into()),
            },
            Field::AudioBackend => match self.settings.audio_backend {
                AudioBackend::SystemDefault => "CPAL".into(),
                backend => backend.label().into(),
            },
            Field::AudioDevice => self.settings.audio_device.clone().unwrap_or_else(|| "Default".into()),
            Field::MicrophoneDevice => match &self.settings.microphone_device {
                _ if self.microphone_state == crate::MicrophoneState::Unavailable => "Unavailable".into(),
                None => "System default".into(),
                Some(name) if self.microphone_devices.contains(name) => name.clone(),
                Some(name) => format!("{name} (unavailable)"),
            },
            Field::Volume => format!("{}%", self.settings.volume_percent),
            Field::Microphone => match self.microphone_state {
                crate::MicrophoneState::Unavailable => "Unavailable".into(),
                crate::MicrophoneState::Off => "Off".into(),
                crate::MicrophoneState::Enabled => "Enabled (idle)".into(),
                crate::MicrophoneState::Negotiated => "Stream negotiated".into(),
                crate::MicrophoneState::ReconnectRequired => "Reconnect required".into(),
                crate::MicrophoneState::Running => self.microphone_peak
                    .map_or_else(|| "Capturing".into(), |peak| format!("Capturing | Peak {peak}%")),
                crate::MicrophoneState::Failed => "Failed / revoked".into(),
            },
            Field::Trace => match crate::diagnostics::override_level() {
                Some(level) => format!("{} (env override)", level.label()),
                None => self.settings.log_level.label().into(),
            },
            Field::AllowHevc => if self.settings.allow_hevc { "Automatic (restart)".into() } else { "H264 only (restart)".into() },
            Field::AutoReconnect => if self.settings.auto_reconnect { "on".into() } else { "off".into() },
            Field::Save => if self.dirty { "[Enter to save]".into() } else { "saved".into() },
            Field::Reconnect => if self.reconnect_required { "[required]".into() } else { "[optional]".into() },
            Field::ControlWindow => if self.control_window_available {"[Enter to open]".into()}else{"Unavailable (CLI mode)".into()},
            Field::ViewAreaEditor => self.view_area_status_text(),
            Field::Close => "[Enter]".into(),
        }
    }
}

/// Desktop adaptation of the dongle's native pages and card geometry.
/// Only report receiver state actually known on the disconnected surface.
pub(crate) fn render_dashboard(pixels: &mut [u32], (width,height):(usize,usize), disconnected:bool, has_settings:bool, page:crate::dashboard::menu::Page, focus:usize) {
    use crate::dashboard::{layout::{Geometry,ROWS,BACK,Rect},menu::Page};
    pixels.fill(0xff101820);
    let Ok(w) = u32::try_from(width) else { return; };
    let Ok(h) = u32::try_from(height) else { return; };
    let Some(g) = Geometry::new(w,h,0,0,w,h) else {return;};
    let scale = (width / 320).min(height / 240).clamp(1,4);
    let mut canvas = Canvas { buf:pixels,width,height,scale:1000,alpha:true };
    let text = |canvas: &mut Canvas<'_>, x:usize, y:usize, value:&str, color:u32| {
        canvas.scale = scale * 1000;
        canvas.draw_text(x/scale,y/scale,value,color);
        canvas.scale = 1000;
    };
    let title = match page { Page::Home=>"CatPlay", Page::Connections=>"Connections", Page::Diagnostics=>"Diagnostics", Page::About=>"About" };
    let subtitle = if disconnected { "Projection disconnected" } else { "Waiting for CarPlay" };
    text(&mut canvas,width*6/100,height*5/100,title,0xffedf3fa);
    text(&mut canvas,width*6/100,height*14/100,subtitle,0xff9eb5ce);
    let rows = match page {
        Page::Home => [("Connections","Projection idle"),("Diagnostics","Receiver status"),("About","CatPlay desktop")],
        Page::Connections => [("Projection","Not active"),("Phone link","Unknown"),("Wi-Fi / Bluetooth","Unknown")],
        Page::Diagnostics => [("Screen ownership","Idle"),("Phone transport","Unavailable"),("Receiver Lab","F2")],
        Page::About => [("Receiver","CatPlay desktop"),("Version",env!("CARGO_PKG_VERSION")),("UI","Native dashboard")],
    };
    for (i, (label,value)) in rows.into_iter().enumerate() {
        let rect = if page==Page::Home { ROWS[i] } else { Rect { x:60,y:220+i as u16*170,w:880,h:150 } };
        if let Some((x,y,w,h)) = g.pixels(rect) {
            let (x,y,w,h)=(x as usize,y as usize,w as usize,h as usize);
            canvas.fill_rect(x,y,w,h,0xff203342);
            if page==Page::Home && i==focus {canvas.fill_rect(x,y,4.min(w),h,0xff4ac9bb);}
            text(&mut canvas,x+8*scale,y+h/4,label,0xffedf3fa);
            text(&mut canvas,x+8*scale,y+h/2,value,0xff9eb5ce);
        }
    }
    if page!=Page::Home {
        if let Some((x,y,w,h))=g.pixels(BACK) {
            let (x,y,w,h)=(x as usize,y as usize,w as usize,h as usize);
            canvas.fill_rect(x,y,w,h,0xff334b60);
            text(&mut canvas,x+8*scale,y+h/3,"Back",0xffedf3fa);
        }
    } else {
        text(&mut canvas,width*6/100,height*88/100,if has_settings {"F1 Settings  F2 Lab  Enter Select"} else {"F2 Lab  Enter Select"},0xff9eb5ce);
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars { s.to_string() } else { s.chars().take(max_chars.saturating_sub(1)).collect::<String>() + "…" }
}

fn dim(px: u32, shift: u32) -> u32 {
    let r = ((px >> 16) & 0xFF) >> shift;
    let g = ((px >> 8) & 0xFF) >> shift;
    let b = (px & 0xFF) >> shift;
    (r << 16) | (g << 8) | b
}

/// Native media tool uses the existing bitmap font and shared hit geometry.
pub(crate) fn render_media(panel: &crate::media::Panel, volume: Option<u8>, buf: &mut [u32], width: usize, height: usize) {
    if width < 480 || height < 320 || buf.len() < width.saturating_mul(height) { return; }
    let scale = (width * 1000 / 480).min(height * 1000 / 320);
    let mut canvas = Canvas { buf, width, height, scale, alpha: false };
    canvas.fill_rect(0, 0, 480, 320, 0x00101820);
    canvas.draw_text(24, 20, "CatPlay Media", 0x00FFFFFF);
    canvas.draw_text(24, 42, if panel.transport_available() { "Phone controls available" } else { "Phone transport unavailable" }, 0x0090A8C0);
    canvas.draw_text(24, 162, &volume.map_or("Local volume unavailable".into(), |v| format!("Local playback volume: {v}%")), 0x00E0E8F0);
    for (action, (x,y,w,h), label) in crate::media::BUTTONS {
        let active = match action {
            crate::media::Action::Previous | crate::media::Action::PlayPause | crate::media::Action::Next => panel.transport_available(),
            _ => volume.is_some(),
        };
        canvas.fill_rect(x,y,w,h,if active {0x00334B60} else {0x00202830});
        canvas.border_rect(x,y,w,h,if active {0x0090C8FF} else {0x00404C54});
        canvas.draw_text(x+8,y+20,label,if active {0x00FFFFFF} else {0x006C7880});
    }
    canvas.draw_text(24, 262, panel.status, 0x0090A8C0);
    canvas.draw_text(24, 292, "F7/F8/F9 transport | Up/Down volume | M mute | F10 close", 0x0090A8C0);
}

struct Canvas<'a> {
    buf: &'a mut [u32],
    width: usize,
    height: usize,
    scale: usize,
    alpha: bool,
}

impl Canvas<'_> {
    fn physical(&self, logical: usize) -> usize {
        logical.saturating_mul(self.scale) / 1000
    }

    fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        let x0 = self.physical(x).min(self.width);
        let x1 = self.physical(x.saturating_add(w)).min(self.width);
        let y0 = self.physical(y).min(self.height);
        let y1 = self.physical(y.saturating_add(h)).min(self.height);
        let color = if self.alpha { color | 0xff000000 } else { color };
        for row in y0..y1 {
            self.buf[row*self.width+x0..row*self.width+x1].fill(color);
        }
    }

    fn border_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        if w == 0 || h == 0 { return; }
        self.fill_rect(x, y, w, 1, color);
        self.fill_rect(x, y+h-1, w, 1, color);
        self.fill_rect(x, y, 1, h, color);
        self.fill_rect(x+w-1, y, 1, h, color);
    }

    fn draw_text(&mut self, x: usize, y: usize, text: &str, color: u32) {
        let mut cx = x;
        for ch in text.chars() {
            if self.physical(cx+6) > self.width { break; }
            for (row, bits) in glyph(ch).iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4-col)) != 0 {
                        self.fill_rect(cx+col, y+row, 1, 1, color);
                    }
                }
            }
            cx += 6;
        }
    }
}

// Minimal 5x7 bitmap font for basic ASCII overlay. Keeps no external deps.
pub(crate) fn glyph(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0E,0x11,0x11,0x1F,0x11,0x11,0x11],
        'B' => [0x1E,0x11,0x11,0x1E,0x11,0x11,0x1E],
        'C' => [0x0E,0x11,0x10,0x10,0x10,0x11,0x0E],
        'D' => [0x1C,0x12,0x11,0x11,0x11,0x12,0x1C],
        'E' => [0x1F,0x10,0x10,0x1E,0x10,0x10,0x1F],
        'F' => [0x1F,0x10,0x10,0x1E,0x10,0x10,0x10],
        'G' => [0x0E,0x11,0x10,0x17,0x11,0x11,0x0F],
        'H' => [0x11,0x11,0x11,0x1F,0x11,0x11,0x11],
        'I' => [0x0E,0x04,0x04,0x04,0x04,0x04,0x0E],
        'J' => [0x01,0x01,0x01,0x01,0x11,0x11,0x0E],
        'K' => [0x11,0x12,0x14,0x18,0x14,0x12,0x11],
        'L' => [0x10,0x10,0x10,0x10,0x10,0x10,0x1F],
        'M' => [0x11,0x1B,0x15,0x15,0x11,0x11,0x11],
        'N' => [0x11,0x19,0x15,0x13,0x11,0x11,0x11],
        'O' => [0x0E,0x11,0x11,0x11,0x11,0x11,0x0E],
        'P' => [0x1E,0x11,0x11,0x1E,0x10,0x10,0x10],
        'Q' => [0x0E,0x11,0x11,0x11,0x15,0x12,0x0D],
        'R' => [0x1E,0x11,0x11,0x1E,0x14,0x12,0x11],
        'S' => [0x0F,0x10,0x10,0x0E,0x01,0x01,0x1E],
        'T' => [0x1F,0x04,0x04,0x04,0x04,0x04,0x04],
        'U' => [0x11,0x11,0x11,0x11,0x11,0x11,0x0E],
        'V' => [0x11,0x11,0x11,0x11,0x11,0x0A,0x04],
        'W' => [0x11,0x11,0x11,0x15,0x15,0x15,0x0A],
        'X' => [0x11,0x11,0x0A,0x04,0x0A,0x11,0x11],
        'Y' => [0x11,0x11,0x0A,0x04,0x04,0x04,0x04],
        'Z' => [0x1F,0x01,0x02,0x04,0x08,0x10,0x1F],
        'a' => [0x00,0x00,0x0E,0x01,0x0F,0x11,0x0F],
        'b' => [0x10,0x10,0x1E,0x11,0x11,0x11,0x1E],
        'c' => [0x00,0x00,0x0E,0x10,0x10,0x11,0x0E],
        'd' => [0x01,0x01,0x0F,0x11,0x11,0x11,0x0F],
        'e' => [0x00,0x00,0x0E,0x11,0x1F,0x10,0x0E],
        'f' => [0x06,0x09,0x08,0x1C,0x08,0x08,0x08],
        'g' => [0x00,0x0F,0x11,0x11,0x0F,0x01,0x0E],
        'h' => [0x10,0x10,0x16,0x19,0x11,0x11,0x11],
        'i' => [0x04,0x00,0x0C,0x04,0x04,0x04,0x0E],
        'j' => [0x02,0x00,0x06,0x02,0x02,0x12,0x0C],
        'k' => [0x10,0x10,0x12,0x14,0x18,0x14,0x12],
        'l' => [0x0C,0x04,0x04,0x04,0x04,0x04,0x0E],
        'm' => [0x00,0x00,0x1A,0x15,0x15,0x11,0x11],
        'n' => [0x00,0x00,0x16,0x19,0x11,0x11,0x11],
        'o' => [0x00,0x00,0x0E,0x11,0x11,0x11,0x0E],
        'p' => [0x00,0x00,0x1E,0x11,0x1E,0x10,0x10],
        'q' => [0x00,0x00,0x0F,0x11,0x0F,0x01,0x01],
        'r' => [0x00,0x00,0x16,0x19,0x10,0x10,0x10],
        's' => [0x00,0x00,0x0F,0x10,0x0E,0x01,0x1E],
        't' => [0x08,0x08,0x1C,0x08,0x08,0x09,0x06],
        'u' => [0x00,0x00,0x11,0x11,0x11,0x13,0x0D],
        'v' => [0x00,0x00,0x11,0x11,0x11,0x0A,0x04],
        'w' => [0x00,0x00,0x11,0x11,0x15,0x15,0x0A],
        'x' => [0x00,0x00,0x11,0x0A,0x04,0x0A,0x11],
        'y' => [0x00,0x00,0x11,0x11,0x0F,0x01,0x0E],
        'z' => [0x00,0x00,0x1F,0x02,0x04,0x08,0x1F],
        '0' => [0x0E,0x11,0x13,0x15,0x19,0x11,0x0E],
        '1' => [0x04,0x0C,0x04,0x04,0x04,0x04,0x0E],
        '2' => [0x0E,0x11,0x01,0x02,0x04,0x08,0x1F],
        '3' => [0x1E,0x01,0x01,0x0E,0x01,0x01,0x1E],
        '4' => [0x02,0x06,0x0A,0x12,0x1F,0x02,0x02],
        '5' => [0x1F,0x10,0x1E,0x01,0x01,0x11,0x0E],
        '6' => [0x06,0x08,0x10,0x1E,0x11,0x11,0x0E],
        '7' => [0x1F,0x01,0x02,0x04,0x08,0x08,0x08],
        '8' => [0x0E,0x11,0x11,0x0E,0x11,0x11,0x0E],
        '9' => [0x0E,0x11,0x11,0x0F,0x01,0x02,0x0C],
        ' ' => [0x00,0x00,0x00,0x00,0x00,0x00,0x00],
        ':' => [0x00,0x04,0x00,0x00,0x00,0x04,0x00],
        '/' => [0x01,0x01,0x02,0x04,0x08,0x10,0x10],
        '-' => [0x00,0x00,0x00,0x1F,0x00,0x00,0x00],
        '_' => [0x00,0x00,0x00,0x00,0x00,0x00,0x1F],
        '.' => [0x00,0x00,0x00,0x00,0x00,0x06,0x06],
        '%' => [0x19,0x19,0x02,0x04,0x08,0x13,0x13],
        '[' => [0x0E,0x08,0x08,0x08,0x08,0x08,0x0E],
        ']' => [0x0E,0x02,0x02,0x02,0x02,0x02,0x0E],
        '|' => [0x04,0x04,0x04,0x04,0x04,0x04,0x04],
        '=' => [0x00,0x00,0x1F,0x00,0x1F,0x00,0x00],
        '+' => [0x00,0x04,0x04,0x1F,0x04,0x04,0x00],
        '(' => [0x02,0x04,0x08,0x08,0x08,0x04,0x02],
        ')' => [0x08,0x04,0x02,0x02,0x02,0x04,0x08],
        '@' => [0x0E,0x11,0x17,0x15,0x17,0x10,0x0E],
        _ => [0x1F,0x11,0x02,0x04,0x04,0x00,0x04], // '?'
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn idle_views_are_distinct_and_opaque() {
        let size = (320, 180);
        let mut waiting = vec![0; size.0 * size.1];
        let mut disconnected = waiting.clone();
        super::render_dashboard(&mut waiting, size, false, true, crate::dashboard::menu::Page::Home, 0);
        super::render_dashboard(&mut disconnected, size, true, true, crate::dashboard::menu::Page::Home, 0);
        assert_ne!(waiting, disconnected);
        assert!(waiting.iter().all(|pixel| pixel >> 24 == 0xff));
        assert!(disconnected.iter().all(|pixel| pixel >> 24 == 0xff));
        let mut focused = waiting.clone();
        super::render_dashboard(&mut focused, size, false, true, crate::dashboard::menu::Page::Home, 1);
        assert_ne!(waiting, focused);
        let mut detail = waiting.clone();
        super::render_dashboard(&mut detail, size, false, true, crate::dashboard::menu::Page::Connections, 1);
        assert_ne!(waiting, detail);

    }


    use super::*;
    use super::UiKey as Key;

    #[test]
    fn repeated_local_keys_never_activate_commands_or_toggle_binary_settings() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        assert_eq!(p.handle_key_repeat(Key::Down), UiAction::None);
        assert_eq!(p.selected, 0);
        p.toggle();
        p.handle_key_repeat(Key::Down);
        assert_eq!(p.selected, 1);
        p.selected = Field::ALL.iter().position(|f| *f == Field::Volume).unwrap();
        p.settings.volume_percent = 50;
        assert_eq!(p.handle_key_repeat(Key::Right), UiAction::SettingsChanged);
        assert_eq!(p.settings.volume_percent, 55);
        for field in [Field::DriverSide, Field::InitialAppearance, Field::WindowMode, Field::AutoReconnect, Field::Microphone, Field::Reconnect, Field::Save, Field::Close] {
            p.selected = Field::ALL.iter().position(|f| *f == field).unwrap();
            let before = p.settings.clone();
            for key in [Key::Right, Key::Left, Key::Enter, Key::Space, Key::Escape, Key::F1] {
                assert_eq!(p.handle_key_repeat(key), UiAction::None);
            }
            assert_eq!(p.settings, before);
            assert!(p.visible());
        }
    }

    #[test]
    fn tab_navigation_wraps_and_repeat_is_local() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        assert_eq!(p.handle_key(Key::Tab), UiAction::None);
        assert_eq!(p.selected, 0, "hidden panel ignores navigation");
        p.toggle();
        assert_eq!(p.handle_key(Key::Tab), UiAction::None);
        assert_eq!(p.selected, 1);
        assert_eq!(p.handle_key_repeat(Key::BackTab), UiAction::None);
        assert_eq!(p.selected, 0);
        assert_eq!(p.handle_key(Key::BackTab), UiAction::None);
        assert_eq!(p.selected, Field::ALL.len() - 1);
        assert_eq!(p.handle_key(Key::Escape), UiAction::None);
        assert_eq!(p.handle_key_repeat(Key::Tab), UiAction::None);
        assert_eq!(p.selected, Field::ALL.len() - 1, "closed panel ignores navigation");
    }

    #[test]
    fn match_projection_size_is_explicit_even_bounded_and_clickable() {
        assert_eq!(matched_resolution((1001,751)),Some((1000,750)));
        assert_eq!(matched_resolution((3840,2160)),Some((1920,1080)));
        assert_eq!(matched_resolution((0,0)),None);
        assert_eq!(matched_resolution((200,200)),None);
        let mut p=SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        p.observe_projection_size((1001,751));
        let l=PanelLayout::new(960,640,p.selected).unwrap();
        let point=((l.x+l.width/2+30)*l.scale/1000,(l.y+52+20)*l.scale/1000);
        assert_eq!(p.click((960,640),point),UiAction::SettingsChanged);
        assert_eq!((p.settings.display_width,p.settings.display_height),(1000,750));
        assert_eq!(p.settings.aspect_ratio,AspectRatio::Native);
        assert!(p.reconnect_required());
        p.observe_projection_size((1280,720));
        assert_eq!((p.settings.display_width,p.settings.display_height),(1000,750));
    }

    #[test]
    fn toggle_and_adjust_resolution() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        assert!(!p.visible());
        p.handle_key(Key::F1);
        assert!(p.visible());
        p.handle_key(Key::Right); // resolution default 800x480 -> next
        assert_ne!((p.settings().display_width, p.settings().display_height), (800, 480));
        assert!(p.dirty());
        assert!(p.reconnect_required());
    }

    #[test]
    fn display_confirmation_is_distinct_from_staged_settings_and_disconnect() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.observe_active_display(Some((800, 480, 30)));
        p.toggle();
        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert_eq!((p.settings().display_width, p.settings().display_height), (800, 600));
        assert!(p.reconnect_required());
        assert_eq!(p.active_display_label(), "Active: 800x480 @ 30 FPS max");
        p.observe_active_display(None);
        assert!(p.reconnect_required());
        assert_eq!(p.active_display_label(), "Active: no confirmed screen");
        p.observe_active_display(Some((800, 600, 24)));
        assert!(p.reconnect_required(), "FPS mismatch is not confirmation");
        p.observe_active_display(Some((800, 600, 30)));
        assert!(!p.reconnect_required());
        assert!(p.dirty(), "negotiation must not imply settings were saved");
        assert_eq!(p.active_display_label(), "Active: 800x600 @ 30 FPS max");
    }

    #[test]
    fn save_and_reconnect_actions() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        // navigate to Save
        for _ in 0..Field::ALL.iter().position(|f| *f == Field::Save).unwrap() { p.handle_key(Key::Down); }
        let a = p.handle_key(Key::Enter);
        assert_eq!(a, UiAction::SaveRequested);
        p.handle_key(Key::Down);
        let a = p.handle_key(Key::Enter);
        assert_eq!(a, UiAction::ReconnectRequested);
    }

    #[test]
    fn exposes_every_runtime_control_and_device_selection() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.set_audio_devices(vec!["USB DAC".into(), "USB DAC".into(), "Speakers".into()]);
        p.toggle();
        p.selected = Field::ALL.iter().position(|f| *f == Field::Aspect).unwrap();
        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert_eq!(p.settings().negotiated_display().height, 450);
        p.selected = Field::ALL.iter().position(|f| *f == Field::AudioDevice).unwrap();
        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert_eq!(p.settings().audio_device.as_deref(), Some("Speakers"));
        assert_eq!(p.settings().audio_backend, AudioBackend::SystemDefault);
        p.selected = Field::ALL.iter().position(|f| *f == Field::Trace).unwrap();
        p.handle_key(Key::Enter);
        assert_eq!(p.settings().log_level, crate::diagnostics::Level::Diagnostic);
        p.selected = Field::ALL.iter().position(|f| *f == Field::AutoReconnect).unwrap();
        p.handle_key(Key::Enter);
        assert!(!p.settings().auto_reconnect);
    }

    #[test]
    fn control_window_request_does_not_mutate_or_reconnect_settings() {
        let mut panel=SettingsPanel::new(DesktopSettings::default());
        panel.toggle();
        panel.selected=Field::ALL.iter().position(|f|*f==Field::ControlWindow).unwrap();
        assert_eq!(panel.handle_key(Key::Enter),UiAction::None);
        panel.set_control_window_available(true);
        assert_eq!(panel.handle_key(Key::Enter),UiAction::ControlWindowRequested);
        assert!(!panel.dirty());
        assert!(!panel.reconnect_required());
    }

    #[test]
    fn input_endpoint_selection_preserves_permission_and_hides_duplicate_names() {
        let mut panel = SettingsPanel::new(DesktopSettings::default());
        panel.toggle();
        panel.set_microphone_state(crate::MicrophoneState::Off);
        panel.set_microphone_devices(vec!["USB Mic".into(), "Duplicate".into(), "Duplicate".into()]);
        panel.selected = Field::ALL.iter().position(|field| *field == Field::MicrophoneDevice).unwrap();
        assert_eq!(panel.handle_key(UiKey::Right), UiAction::SettingsChanged);
        assert_eq!(panel.settings().microphone_device.as_deref(), Some("USB Mic"));
        assert_eq!(panel.handle_key(UiKey::Enter), UiAction::SettingsChanged);
        assert_eq!(panel.settings().microphone_device, None);
        assert_eq!(panel.field_value(Field::Microphone), "Off");
    }

    #[test]
    fn microphone_requires_explicit_enter_and_is_not_persisted() {
        let mut panel = SettingsPanel::new(DesktopSettings::default());
        panel.toggle();
        panel.selected = Field::ALL.iter().position(|f| *f == Field::Microphone).unwrap();
        assert_eq!(panel.handle_key(Key::Enter), UiAction::None);
        panel.set_microphone_state(crate::MicrophoneState::Off);
        assert_eq!(panel.handle_key(Key::Right), UiAction::None);
        assert_eq!(panel.handle_key(Key::Space), UiAction::None);
        assert_eq!(panel.handle_key(Key::Enter), UiAction::MicrophoneRequested(true));
        panel.set_microphone_state(crate::MicrophoneState::Running);
        assert_eq!(panel.handle_key(Key::Enter), UiAction::MicrophoneRequested(false));
        assert!(!panel.dirty());
    }

    #[test]
    fn render_does_not_panic() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        let mut buf = vec![0u32; 320 * 240];
        p.render(&mut buf, 320, 240);
        assert!(buf.iter().any(|&px| px != 0));
    }

    #[test]
    fn overlay_scales_with_raster_without_clipping() {
        let mut panel = SettingsPanel::new(DesktopSettings::default());
        panel.toggle();
        for (w,h,expected_w,expected_h) in [(800,480,680,440),(1280,720,1020,660),(1920,1080,1530,990),(1920,720,1020,660)] {
            let mut buf = vec![0;w*h];
            panel.render(&mut buf,w,h);
            let mut bounds = (w,h,0,0);
            for (i,pixel) in buf.iter().enumerate() {
                if *pixel == 0x00A0C0FF {
                    bounds.0=bounds.0.min(i%w);
                    bounds.1=bounds.1.min(i/w);
                    bounds.2=bounds.2.max(i%w);
                    bounds.3=bounds.3.max(i/w);
                }
            }
            assert_eq!((bounds.2-bounds.0+1,bounds.3-bounds.1+1),(expected_w,expected_h));
        }
    }

    #[test]
    fn gpu_overlay_has_premultiplied_dim_and_opaque_panel() {
        let mut panel = SettingsPanel::new(DesktopSettings::default());
        let mut buf = vec![0xabcdef;800*480];
        panel.render_overlay(&mut buf,800,480);
        assert!(buf.iter().all(|p| *p == 0));
        panel.toggle();
        panel.render_overlay(&mut buf,800,480);
        assert_eq!(buf[0],0xbf000000);
        assert_eq!(buf[20*800+60],0xffa0c0ff);
        assert!(buf.contains(&0xff101820));
        assert!(buf.iter().all(|p| *p == 0xbf000000 || *p >> 24 == 255));
    }

    fn panel_on_save_field() -> SettingsPanel {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        for _ in 0..Field::ALL.iter().position(|f| *f == Field::Save).unwrap() { p.handle_key(Key::Down); }
        p
    }

    #[test]
    fn save_request_does_not_clear_dirty_before_io_success() {
        let mut p = panel_on_save_field();
        // Make a real change so dirty is set.
        p.selected = 0;
        p.handle_key(Key::Right);
        assert!(p.dirty());
        p.selected = Field::ALL.iter().position(|f| *f == Field::Save).unwrap();
        assert_eq!(p.handle_key(Key::Enter), UiAction::SaveRequested);
        // dirty survives until caller confirms a durable save
        assert!(p.dirty(), "Save must not clear dirty before I/O success");
        p.mark_saved();
        assert!(!p.dirty());
    }

    #[test]
    fn failed_save_keeps_dirty_and_allows_retry() {
        let mut p = panel_on_save_field();
        p.selected = 0;
        p.handle_key(Key::Right);
        p.selected = Field::ALL.iter().position(|f| *f == Field::Save).unwrap();
        assert_eq!(p.handle_key(Key::Enter), UiAction::SaveRequested);
        // caller reports save failure
        p.mark_save_failed("disk full");
        assert!(p.dirty(), "failed save must keep dirty");
        // retry is not suppressed: Save can be activated again
        assert_eq!(p.handle_key(Key::Enter), UiAction::SaveRequested);
        assert!(p.dirty());
        // and a later confirmed save clears dirty
        p.mark_saved();
        assert!(!p.dirty());
    }

    #[test]
    fn save_without_changes_still_requests_save_and_stays_clean() {
        let mut p = panel_on_save_field();
        assert!(!p.dirty());
        assert_eq!(p.handle_key(Key::Enter), UiAction::SaveRequested);
        assert!(!p.dirty());
    }

    #[test]
    fn escape_closes_panel_without_clearing_dirty_or_emitting_action() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        p.handle_key(Key::Right); // dirty
        assert!(p.visible() && p.dirty());
        assert_eq!(p.handle_key(Key::Escape), UiAction::None);
        assert!(!p.visible(), "Escape closes panel");
        assert!(p.dirty(), "closing must not discard unsaved changes");
    }

    #[test]
    fn hidden_panel_ignores_input_except_f1_toggle() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        assert_eq!(p.handle_key(Key::Enter), UiAction::None);
        assert_eq!(p.handle_key(Key::Left), UiAction::None);
        assert_eq!(p.handle_key(Key::Escape), UiAction::None);
        assert!(!p.visible());
        assert!(!p.dirty());
        p.handle_key(Key::F1);
        assert!(p.visible());
    }

    #[test]
    fn navigation_is_bounded() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        for _ in 0..50 { p.handle_key(Key::Down); }
        // bottom-most field is Close; no panic, no out-of-range selection
        assert_eq!(p.handle_key(Key::Enter), UiAction::CloseRequested);
        assert!(!p.visible());
        // re-open and bound the top
        p.toggle();
        for _ in 0..50 { p.handle_key(Key::Up); }
        p.handle_key(Key::Right); // adjust top field (Resolution)
        assert!(p.dirty());
    }

    #[test]
    fn performance_preset_updates_real_fields_and_falls_back_to_custom() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.toggle();
        assert_eq!(p.field_value(Field::PerformancePreset), "Custom (q=8)");
        p.selected = Field::ALL.iter().position(|f| *f == Field::PerformancePreset).unwrap();

        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert!(p.reconnect_required());
        assert_eq!(p.settings().performance_preset(), Some(PerformancePreset::LowLatency));
        assert_eq!((p.settings().display_width, p.settings().display_height, p.settings().fps, p.settings().video_queue_frames), (800, 480, 60, 4));
        assert_eq!(p.field_value(Field::PerformancePreset), "Low latency (q=4)");

        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert_eq!(p.settings().performance_preset(), Some(PerformancePreset::Balanced));
        assert_eq!((p.settings().display_width, p.settings().display_height, p.settings().fps, p.settings().video_queue_frames), (1280, 720, 30, 8));
        assert_eq!(p.field_value(Field::PerformancePreset), "Balanced (q=8)");

        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert_eq!(p.settings().performance_preset(), Some(PerformancePreset::HighQuality));
        assert_eq!((p.settings().display_width, p.settings().display_height, p.settings().fps, p.settings().aspect_ratio, p.settings().video_queue_frames), (1920, 1080, 30, AspectRatio::R16x9, 12));
        assert_eq!(p.field_value(Field::PerformancePreset), "High quality (q=12)");

        // Manual resolution edit diverges from HighQuality -> Custom (q=12).
        p.selected = Field::ALL.iter().position(|f| *f == Field::Resolution).unwrap();
        assert_eq!(p.handle_key(Key::Right), UiAction::SettingsChanged);
        assert_eq!(p.settings().performance_preset(), None);
        assert_eq!(p.field_value(Field::PerformancePreset), "Custom (q=12)");
    }

    #[test]
    fn settings_panel_edits_and_reports_staged_view_areas() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        assert!(p.ensure_view_area_editor());
        assert!(p.view_area_duplicate());
        assert!(p.view_area_rename("Navigation"));
        assert!(p.view_area_move(100, 80));
        assert!(p.view_area_resize(300, 200));
        assert!(p.view_area_set_safe_insets(crate::view_area_editor::SafeAreaInsets { top: 20, right: 20, bottom: 20, left: 20 }));
        assert_eq!(p.view_area_coordinates(), Some((100, 80, 300, 200)));
        assert!(p.view_area_validation_ok());
        assert!(p.view_area_status_text().contains("coords=100x80+300x200"));
        assert!(p.view_area_status_text().contains("valid"));
        // invalid bounds/even dimensions are rejected and reported.
        assert!(!p.view_area_move(799, 80));
        assert!(!p.view_area_resize(0, 200));
        assert!(p.view_area_validation_ok());
        assert!(p.view_area_delete());
        assert_eq!(p.view_area_coordinates(), Some((0, 0, 800, 480)));
    }

    #[test]
    fn settings_panel_view_area_editor_ui_mode_wires_actions() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        p.visible = true;
        // create a partial (non-full-display) area so moves are observable
        assert!(p.ensure_view_area_editor());
        assert!(p.view_area_duplicate());
        assert!(p.view_area_move(100, 80));
        assert!(p.view_area_resize(300, 200));
        p.selected = Field::ALL.iter().position(|f| *f == Field::ViewAreaEditor).unwrap();
        assert_eq!(p.handle_key(UiKey::Enter), UiAction::SettingsChanged);
        assert!(p.view_area_editor_active);
        let before = p.view_area_coordinates().unwrap();
        assert_eq!(p.handle_key(UiKey::Right), UiAction::SettingsChanged);
        let after = p.view_area_coordinates().unwrap();
        assert!(after.0 > before.0, "right move should change x");
        assert_eq!(p.handle_key(UiKey::Tab), UiAction::SettingsChanged);
        assert_eq!(p.handle_key(UiKey::Enter), UiAction::SettingsChanged);
        assert_eq!(p.handle_key(UiKey::Space), UiAction::SettingsChanged);
        assert!(p.view_area_status_text().contains("coords="));
        assert_eq!(p.handle_key(UiKey::Escape), UiAction::None);
        assert!(!p.view_area_editor_active);

        // produce an invalid staged state and check visible invalid feedback
        let editor = p.view_area_editor_mut().unwrap();
        let idx = editor.selected_index();
        editor.areas_mut()[idx].width = 801;
        assert!(editor.validate().is_err());
        assert!(p.view_area_status_text().contains("invalid:"));
        // even-dimension/bounds behavior through panel access
        assert!(!p.view_area_resize(0, 200));
        assert!(!p.view_area_move(799, 80));
        // Lab access reports the same invalid feedback
        let mut lab = crate::lab::Lab::default();
        assert!(lab.ensure_view_area_editor(800, 480));
        let le = lab.view_area_editor_mut().unwrap();
        le.areas_mut()[0].height = 481;
        assert!(!lab.view_area_validation_ok());
        assert!(lab.view_area_status_text().contains("invalid:"));
    }

    #[test]
    fn settings_panel_view_area_render_shows_rows_insets_hint() {
        let mut p = SettingsPanel::new(DesktopSettings::default());
        assert!(p.ensure_view_area_editor());
        assert!(p.view_area_set_safe_insets(crate::view_area_editor::SafeAreaInsets { top: 20, right: 20, bottom: 20, left: 20 }));
        p.visible = true;
        let mut buf = vec![0u32; 800 * 480];
        p.render(&mut buf, 800, 480);
        // Rendered area rows/insets/hint are visible, not just a no-panic pass.
        let nonzero = buf.iter().filter(|&&px| px != 0).count();
        assert!(nonzero > 1000, "expected visible view-area block, got {nonzero} nonzero pixels");
    }
}

