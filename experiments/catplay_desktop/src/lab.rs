//! Receiver laboratory: bounded, sanitized snapshots and local native diagnostics.
//! No network, credentials, raw packets, device identifiers or media samples.
use crate::SourceDiagnostics;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Advertised {
    pub display: (u16, u16, u32),
    pub displays: usize,
    pub hid_devices: usize,
    pub audio_input_rows: usize,
    pub audio_output_rows: usize,
    pub audio_latency_rows: usize,
}

/// Only receiver-generated, allowlisted protocol fields. Never serialize the
/// original /info message (it contains device identifiers and other payloads).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProtocolDetails {
    pub rows: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolEvent {
    pub sequence: u64,
    pub elapsed_ms: u64,
    pub kind: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    DayMode,
    NightMode,
    LimitUi,
    RestoreUi,
    TouchTest,
    Input(InputAction),
}
impl Command {
    pub fn label(self) -> &'static str {
        match self {
            Self::DayMode => "Day mode",
            Self::NightMode => "Night mode",
            Self::LimitUi => "Limited UI on",
            Self::RestoreUi => "Limited UI off",
            Self::TouchTest => "Test tap",
            Self::Input(a) => a.label(),
        }
    }
}

/// The lab deliberately exposes only complete, discrete HID pulses; no raw
/// arbitrary report injection or simulated keyboard text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAction {
    Select,
    Home,
    Back,
    Left,
    Right,
    Up,
    Down,
    RotateLeft,
    RotateRight,
    PlayPause,
    Next,
    Previous,
}
impl InputAction {
    pub const ALL: [Self; 12] = [
        Self::Left,
        Self::Right,
        Self::Up,
        Self::Down,
        Self::Select,
        Self::Back,
        Self::Home,
        Self::RotateLeft,
        Self::RotateRight,
        Self::PlayPause,
        Self::Previous,
        Self::Next,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Select => "Select",
            Self::Home => "Home",
            Self::Back => "Back",
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::RotateLeft => "Rotate -1",
            Self::RotateRight => "Rotate +1",
            Self::PlayPause => "Play/pause",
            Self::Next => "Next track",
            Self::Previous => "Previous track",
        }
    }
    pub fn is_media(self) -> bool {
        matches!(self, Self::PlayPause | Self::Next | Self::Previous)
    }
    pub fn pulse(self) -> InputPulse {
        use catplay_hid::{KnobReport, MediaButton, MediaButtonsReport};
        let knob = match self {
            Self::Select => KnobReport::new(true, false, false, 0, 0, 0),
            Self::Home => KnobReport::new(false, true, false, 0, 0, 0),
            Self::Back => KnobReport::new(false, false, true, 0, 0, 0),
            Self::Left => KnobReport::new(false, false, false, -127, 0, 0),
            Self::Right => KnobReport::new(false, false, false, 127, 0, 0),
            Self::Up => KnobReport::new(false, false, false, 0, -127, 0),
            Self::Down => KnobReport::new(false, false, false, 0, 127, 0),
            Self::RotateLeft => KnobReport::new(false, false, false, 0, 0, -1),
            Self::RotateRight => KnobReport::new(false, false, false, 0, 0, 1),
            Self::PlayPause | Self::Next | Self::Previous => {
                let button = match self {
                    Self::PlayPause => MediaButton::PlayPause,
                    Self::Next => MediaButton::NextTrack,
                    _ => MediaButton::PrevTrack,
                };
                return InputPulse::Media(
                    MediaButtonsReport::new(button).to_bytes(),
                    MediaButtonsReport::new(MediaButton::None).to_bytes(),
                );
            }
        };
        InputPulse::Knob(knob.to_bytes(), KnobReport::new(false, false, false, 0, 0, 0).to_bytes())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputPulse {
    Knob([u8; 4], [u8; 4]),
    Media([u8; 1], [u8; 1]),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InputCapabilities {
    pub single_touch: bool,
    pub knob: bool,
    pub media: bool,
}
impl InputCapabilities {
    pub fn allows(self, action: InputAction) -> bool {
        if action.is_media() { self.media } else { self.knob }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Accepted,
    Rejected,
    TimedOut,
    Failed,
}
#[derive(Debug, Clone, Default)]
pub struct Receipt(std::sync::Arc<std::sync::atomic::AtomicU8>);
impl Receipt {
    pub fn complete(&self, outcome: Outcome) {
        if outcome != Outcome::Pending {
            let _ = self.0.compare_exchange(
                0,
                outcome as u8,
                std::sync::atomic::Ordering::Release,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
    pub fn outcome(&self) -> Outcome {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            1 => Outcome::Accepted,
            2 => Outcome::Rejected,
            3 => Outcome::TimedOut,
            4 => Outcome::Failed,
            _ => Outcome::Pending,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    Navigate(i32),
    Page(usize),
    Scroll(i32),
    Close,
    Export,
    Keyframe,
    Arm(Command),
    Confirm,
    Target(u16, u16),
}

/// Shared draw/hit geometry. No dependence on the decoded raster size.
#[derive(Debug, Clone, Copy)]
struct Layout {
    scale: usize,
    m: usize,
    line: usize,
    y0: usize,
    footer: usize,
    width: usize,
}
impl Layout {
    fn new(width: usize, height: usize) -> Option<Self> {
        if width < 280 || height < 220 {
            return None;
        }
        let scale = (width / 440).clamp(1, 4).min((height / 300).max(1));
        let m = 12 * scale;
        let line = 15 * scale;
        Some(Self {
            scale,
            m,
            line,
            y0: m + line * 3 + scale * 4,
            footer: height.saturating_sub(line * 2),
            width,
        })
    }
    fn tab(&self, i: usize) -> (usize, usize) {
        let span = self.width.saturating_sub(self.m * 2);
        let n = Page::ALL.len();
        (self.m + i * span / n, self.m + (i + 1) * span / n)
    }
    fn nav(&self, i: usize) -> (usize, usize) {
        let span = self.width.saturating_sub(self.m * 2);
        (self.m + i * span / 5, self.m + (i + 1) * span / 5)
    }
    fn control(&self, i: usize) -> (usize, usize, usize, usize) {
        let col = i % 2;
        let row = i / 2;
        let span = self.width.saturating_sub(self.m * 2);
        (self.m + col * span / 2, self.y0 + row * self.line, span / 2, self.line)
    }
    fn input_button(&self, i: usize) -> (usize, usize, usize, usize) {
        let span = self.width.saturating_sub(self.m * 2);
        let col = i % 3;
        let row = i / 3;
        (self.m + col * span / 3, self.y0 + row * self.line, span / 3, self.line)
    }
    fn target_rect(&self) -> (usize, usize, usize, usize) {
        let top = self.y0 + 5 * self.line;
        (self.m, top, self.width - self.m * 2, self.footer.saturating_sub(top + self.line))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub connected: bool,
    pub screen_owned: bool,
    pub screen_configured: bool,
    pub active_display: Option<(u16, u16, u32)>,
    pub advertised: Option<Advertised>,
    pub main: Option<(u32, u16, bool)>,
    pub alt: Option<(u32, u16, bool)>,
    pub main_owned: bool,
    pub alt_owned: bool,
    pub microphone_enabled: bool,
    pub microphone_negotiated: bool,
    pub generation: Option<u64>,
    pub reconnect_required: bool,
    pub input: InputCapabilities,
}

/// One coherent observation of the receiver session, advertisement and
/// event ring. Missing means the receiver lock was unavailable.
#[derive(Debug, Clone)]
pub struct Observation {
    pub session: Session,
    pub protocol: Option<std::sync::Arc<ProtocolDetails>>,
    pub events: Vec<ProtocolEvent>,
}
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct PacingSnapshot {
    pub decode_samples: u64,
    pub decode_lead_mean_ms: f64,
    pub decode_lead_max_ms: f64,
    pub decoded_wait_mean_ms: f64,
    pub decoded_wait_max_ms: f64,
    pub submit_late_mean_ms: f64,
    pub submit_late_max_ms: f64,
    pub interval_error_mean_ms: f64,
    pub interval_error_max_ms: f64,
    pub update_call_mean_ms: f64,
    pub update_call_max_ms: f64,
    pub fresh: u64,
    pub late_over_period: u64,
    pub blocked_ticks: u64,
    pub redraws: u64,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecoderSnapshot {
    pub outputs: u64,
    pub gpu_surfaces: u64,
    pub decode_us: u64,
    pub decode_max_us: u64,
    pub copy_us: u64,
    pub copy_max_us: u64,
    pub buffered: usize,
    pub ready: usize,
}
#[derive(Debug, Default, Clone, Copy)]
pub struct Sample {
    pub elapsed_ms: u64,
    pub backend: &'static str,
    pub presented_fps: f64,
    pub decoded_fps: f64,
    pub mean_decode_ms: f64,
    pub max_decode_ms: f64,
    pub max_late_ms: f64,
    pub raster: Option<(usize, usize)>,
    pub codec_errors: u64,
    pub source: Option<SourceDiagnostics>,
    pub session: Option<Session>,
    pub desired: Option<(u16, u16, u32)>,
    pub pacing: Option<PacingSnapshot>,
    pub decoder: Option<DecoderSnapshot>,
}
const HISTORY: usize = 120;
const EVENTS: usize = 64;
pub const TIMELINE_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineDirection {
    Incoming,
    Outgoing,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineCategory {
    Rtsp,
    Iap2,
    Session,
    Diagnostic,
}

/// A safe, bounded timeline value; details must be allowlisted summaries, not payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineEntry {
    pub sequence: u64,
    pub elapsed_ms: u64,
    pub direction: TimelineDirection,
    pub category: TimelineCategory,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimelineFilter {
    pub direction: Option<TimelineDirection>,
    pub category: Option<TimelineCategory>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Timeline {
    entries: VecDeque<TimelineEntry>,
    next_sequence: u64,
}

impl Timeline {
    pub fn push(
        &mut self,
        elapsed_ms: u64,
        direction: TimelineDirection,
        category: TimelineCategory,
        summary: impl Into<String>,
    ) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        if self.entries.len() == TIMELINE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(TimelineEntry {
            sequence,
            elapsed_ms,
            direction,
            category,
            summary: summary.into(),
        });
        sequence
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &TimelineEntry> {
        self.entries.iter()
    }

    pub fn search<'a>(
        &'a self,
        query: &str,
        filter: TimelineFilter,
    ) -> impl Iterator<Item = &'a TimelineEntry> + 'a {
        let query = query.trim().to_lowercase();
        self.entries.iter().filter(move |entry| {
            filter.direction.is_none_or(|value| entry.direction == value)
                && filter.category.is_none_or(|value| entry.category == value)
                && (query.is_empty() || entry.summary.to_lowercase().contains(&query))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Overview,
    Video,
    Audio,
    Capabilities,
    Events,
    Inputs,
    Controls,
}
impl Page {
    const ALL: [Self; 7] = [
        Self::Overview,
        Self::Video,
        Self::Audio,
        Self::Capabilities,
        Self::Events,
        Self::Inputs,
        Self::Controls,
    ];
    fn name(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Capabilities => "Capabilities",
            Self::Events => "Events",
            Self::Inputs => "Inputs",
            Self::Controls => "Controls",
        }
    }
}
#[derive(Debug, Clone, Copy)]
struct Event {
    elapsed_ms: u64,
    kind: &'static str,
}
#[derive(Debug)]
pub struct Lab {
    pub visible: bool,
    revision: u64,
    page: usize,
    offset: usize,
    history: VecDeque<Sample>,
    events: VecDeque<Event>,
    status: String,
    last_keyframe_ms: Option<u64>,
    protocol: Option<std::sync::Arc<ProtocolDetails>>,
    protocol_events: Vec<ProtocolEvent>,
    protocol_current: bool,
    armed: Option<(Command, u64)>,
    last_command_ms: Option<u64>,
    pending: Option<(Command, u64, u64, Receipt)>,
    touch_target: (u16, u16),
    touch_hold: Option<(u64, (u16, u16), u64)>,
    view_area_editor: Option<crate::view_area_editor::ViewAreaEditor>,
}
impl Default for Lab {
    fn default() -> Self {
        Self {
            visible: false,
            revision: 0,
            page: 0,
            offset: 0,
            history: VecDeque::with_capacity(HISTORY),
            events: VecDeque::with_capacity(EVENTS),
            status: String::new(),
            last_keyframe_ms: None,
            protocol: None,
            protocol_events: Vec::new(),
            protocol_current: false,
            armed: None,
            last_command_ms: None,
            pending: None,
            touch_target: (500, 500),
            touch_hold: None,
            view_area_editor: None,
        }
    }
}
impl Lab {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
    pub fn sample(&mut self, s: Sample) {
        self.changed();
        if let Some(session) = s.session {
            if let Some(advertised) = session.advertised {
                let (w, h, _) = advertised.display;
                let _ = self.ensure_view_area_editor(w, h);
            }
        }
        if let Some(prev) = self.history.back().copied() {
            if let (Some(a), Some(b)) = (prev.session, s.session) {
                if a.connected != b.connected {
                    self.event(s.elapsed_ms, if b.connected { "Session connected" } else { "Session disconnected" });
                }
                if a.generation != b.generation {
                    self.event(s.elapsed_ms, "Video generation changed");
                }
                if a.screen_owned != b.screen_owned {
                    self.event(s.elapsed_ms, "Screen ownership changed");
                }
                if a.main_owned != b.main_owned || a.alt_owned != b.alt_owned {
                    self.event(s.elapsed_ms, "Audio ownership changed");
                }
                if a.main != b.main || a.alt != b.alt {
                    self.event(s.elapsed_ms, "Audio stream state changed");
                }
                if a.microphone_enabled != b.microphone_enabled {
                    self.event(s.elapsed_ms, "Microphone permission changed");
                }
                if a.microphone_negotiated != b.microphone_negotiated {
                    self.event(s.elapsed_ms, "Microphone lease changed");
                }
                if a.advertised != b.advertised {
                    self.event(s.elapsed_ms, "Advertised capabilities changed");
                }
                if a.active_display != b.active_display {
                    self.event(s.elapsed_ms, "Active display changed");
                }
            }
            if s.codec_errors > prev.codec_errors {
                self.event(s.elapsed_ms, "Decoder error counter increased");
            }
            if let (Some(a), Some(b)) = (prev.source, s.source) {
                if b.video_overflows > a.video_overflows {
                    self.event(s.elapsed_ms, "Video queue overflow");
                }
                if b.main_pcm_short_frames > a.main_pcm_short_frames || b.alt_pcm_short_frames > a.alt_pcm_short_frames {
                    self.event(s.elapsed_ms, "PCM short-read counter increased");
                }
            }
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(s);
    }
    fn event(&mut self, elapsed_ms: u64, kind: &'static str) {
        if self.events.len() == EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(Event { elapsed_ms, kind });
    }
    pub fn toggle(&mut self) {
        if self.armed.take().is_some() {
            self.status.clear();
        }
        self.visible = !self.visible;
        self.offset = 0;
        self.changed();
    }
    pub fn view_area_editor(&self) -> Option<&crate::view_area_editor::ViewAreaEditor> {
        self.view_area_editor.as_ref()
    }
    pub fn view_area_editor_mut(&mut self) -> Option<&mut crate::view_area_editor::ViewAreaEditor> {
        self.view_area_editor.as_mut()
    }
    pub fn ensure_view_area_editor(&mut self, width: u16, height: u16) -> bool {
        // Keep staged areas but revalidate them against the advertised display.
        // An unusable display size drops the editor, matching a fresh `new`.
        match self.view_area_editor.as_mut() {
            Some(editor) if editor.display_size() != (width, height) => {
                if !editor.set_display_size(width, height) {
                    self.view_area_editor = None;
                }
            }
            Some(_) => {}
            None => self.view_area_editor = crate::view_area_editor::ViewAreaEditor::new(width, height),
        }
        self.view_area_editor.is_some()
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
    pub fn navigate(&mut self, direction: i32) {
        self.select_page((self.page as i32 + direction).rem_euclid(Page::ALL.len() as i32) as usize);
    }
    pub fn select_page(&mut self, page: usize) {
        if page >= Page::ALL.len() || self.page == page {
            return;
        }
        if self.armed.take().is_some() {
            self.status.clear();
        }
        self.page = page;
        self.offset = 0;
        self.changed();
    }
    pub fn scroll(&mut self, direction: i32) {
        self.changed();
        self.offset = (self.offset as i32 + direction).clamp(0, 65535) as usize;
    }
    pub fn controls_page(&self) -> bool {
        Page::ALL[self.page] == Page::Controls
    }
    fn inputs_page(&self) -> bool {
        Page::ALL[self.page] == Page::Inputs
    }
    fn command_page(&self) -> bool {
        self.controls_page() || self.inputs_page()
    }
    fn input_caps(&self) -> InputCapabilities {
        self.history
            .back()
            .and_then(|s| s.session)
            .map(|s| s.input)
            .unwrap_or_default()
    }
    fn input_available(&self, a: InputAction) -> bool {
        self.input_caps().allows(a)
    }
    pub fn keyframe(&mut self, now_ms: u64, source: &dyn crate::PresentationSource) {
        if !self.visible || !self.controls_page() {
            return;
        }
        self.changed();
        if self
            .last_keyframe_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < 1000)
        {
            self.status = "Keyframe request rate limited".into();
            return;
        }
        self.last_keyframe_ms = Some(now_ms);
        if source.lab_request_keyframe() {
            self.status = "Keyframe requested (not acknowledged)".into();
            self.event(now_ms, "Operator requested keyframe");
        } else {
            self.status = "Keyframe unavailable: no current owned screen or busy".into();
        }
    }
    pub fn observe(&mut self, observation: Option<Observation>) -> Option<Session> {
        self.protocol_current = observation.is_some();
        let session = observation.map(|mut o| {
            self.protocol = o.protocol;
            if o.events.len() > EVENTS {
                o.events.drain(..o.events.len() - EVENTS);
            }
            self.protocol_events = o.events;
            o.session
        });
        self.changed();
        session
    }
    pub fn arm_command(&mut self, command: Command) {
        let allowed_page = match command {
            Command::Input(_) => self.inputs_page(),
            _ => self.controls_page(),
        };
        if self.visible && allowed_page {
            self.armed = None;
            if matches!(command,Command::Input(a) if !self.input_available(a))
                || (command == Command::TouchTest && !self.input_caps().single_touch)
            {
                self.status = "Compatible HID descriptor not advertised".into();
                self.changed();
                return;
            }
            self.armed = self
                .history
                .back()
                .and_then(|s| s.session)
                .and_then(|s| s.generation)
                .map(|g| (command, g));
            self.status = if self.armed.is_some() {
                format!("{}: Enter to send", command.label())
            } else {
                "No confirmed screen generation".into()
            };
            self.changed();
        }
    }
    pub fn confirm_command(&mut self, now_ms: u64, source: &dyn crate::PresentationSource) {
        if !self.visible || !self.command_page() {
            return;
        }
        let Some((cmd, generation)) = self.armed.take() else {
            return;
        };
        self.changed();
        if self
            .last_command_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < 1000)
        {
            self.status = "Command rate limited".into();
            return;
        }
        self.last_command_ms = Some(now_ms);
        if self.pending.is_some() || self.touch_hold.is_some() {
            self.status = "Another test is pending".into();
            return;
        }
        if cmd == Command::TouchTest {
            if source.lab_touch(generation, self.touch_target, true) {
                self.touch_hold = Some((generation, self.touch_target, now_ms.saturating_add(120)));
                self.status = "Test touch down; automatic release".into();
                self.event(now_ms, "Test touch down");
            } else {
                self.status = "Touch unavailable".into();
            }
        } else if let Command::Input(action) = cmd {
            if source.lab_input(generation, action) {
                self.status = format!("{} pulse sent (HID best effort)", action.label());
                self.event(now_ms, action.label());
            } else {
                self.status = "Input unavailable: session or descriptor changed".into();
            }
        } else if let Some(receipt) = source.lab_command(cmd, generation) {
            self.event(now_ms, cmd.label());
            self.pending = Some((cmd, generation, now_ms, receipt));
            self.status = format!("{} awaiting RTSP response", cmd.label());
        } else {
            self.status = "Command unavailable: no current owned screen or busy".into();
        }
    }
    pub fn tick(&mut self, now_ms: u64, focused: bool, source: &dyn crate::PresentationSource) {
        if !focused && self.armed.take().is_some() {
            self.status = "Command cancelled: focus lost".into();
            self.changed();
        }
        if let Some((generation, point, due)) = self.touch_hold {
            if now_ms >= due || !self.visible || !focused {
                let sent = source.lab_touch(generation, point, false);
                self.touch_hold = None;
                self.status = if sent {
                    "Test tap sent (HID best effort)"
                } else {
                    "Touch ended or generation revoked"
                }
                .into();
                self.event(now_ms, "Test touch ended");
                self.changed();
            }
        }
        if let Some((cmd, generation, started, receipt)) = self.pending.as_ref() {
            let outcome = receipt.outcome();
            let stale = self
                .history
                .back()
                .and_then(|s| s.session)
                .is_some_and(|s| s.generation != Some(*generation) || !s.connected || !s.screen_owned);
            if outcome != Outcome::Pending || stale || now_ms.saturating_sub(*started) > 11000 {
                let detail = if stale {
                    "Session changed"
                } else {
                    match outcome {
                        Outcome::Accepted => "RTSP accepted",
                        Outcome::Rejected => "RTSP rejected",
                        Outcome::TimedOut => "RTSP timeout",
                        Outcome::Failed => "RTSP failed",
                        Outcome::Pending => "Response not observed",
                    }
                };
                self.status = format!("{}: {detail}", cmd.label());
                self.event(now_ms, detail);
                self.pending = None;
                self.changed();
            }
        }
    }
    pub fn release_test(&mut self, source: &dyn crate::PresentationSource) {
        if let Some((generation, point, _)) = self.touch_hold.take() {
            source.lab_touch(generation, point, false);
        }
        self.armed = None;
    }
    pub fn hit(&self, width: usize, height: usize, x: usize, y: usize) -> Option<Click> {
        if !self.visible || x >= width || y >= height {
            return None;
        }
        let l = Layout::new(width, height)?;
        if y >= l.m + l.line && y < l.m + 2 * l.line {
            for i in 0..Page::ALL.len() {
                let (a, b) = l.tab(i);
                if x >= a && x < b {
                    return Some(Click::Page(i));
                }
            }
        }
        if y >= l.m + 2 * l.line && y < l.m + 3 * l.line {
            for (i, c) in [
                Click::Navigate(-1),
                Click::Navigate(1),
                Click::Scroll(-1),
                Click::Scroll(1),
                Click::Close,
            ]
            .into_iter()
            .enumerate()
            {
                let (a, b) = l.nav(i);
                if x >= a && x < b {
                    return Some(c);
                }
            }
        }
        if self.inputs_page() {
            for i in 0..=InputAction::ALL.len() {
                let (a, b, w, h) = l.input_button(i);
                if y >= b && y < b + h && x >= a && x < a + w && b + h <= l.footer {
                    return Some(if i == InputAction::ALL.len() {
                        Click::Confirm
                    } else {
                        Click::Arm(Command::Input(InputAction::ALL[i]))
                    });
                }
            }
        }
        if self.controls_page() {
            for (i, c) in [
                Click::Keyframe,
                Click::Export,
                Click::Arm(Command::DayMode),
                Click::Arm(Command::NightMode),
                Click::Arm(Command::LimitUi),
                Click::Arm(Command::RestoreUi),
                Click::Arm(Command::TouchTest),
                Click::Confirm,
            ]
            .into_iter()
            .enumerate()
            {
                let (a, b, w, h) = l.control(i);
                if y >= b && y < b + h && x >= a && x < a + w && b + h <= l.footer {
                    return Some(c);
                }
            }
            let (a, b, w, h) = l.target_rect();
            if w > 0 && h >= l.scale * 8 && x >= a && x < a + w && y >= b && y < b + h {
                return Some(Click::Target(((x - a) * 1000 / w) as u16, ((y - b) * 1000 / h) as u16));
            }
        }
        None
    }
    pub fn click(&mut self, hit: Click, now_ms: u64, source: &dyn crate::PresentationSource, dir: Option<&Path>) {
        match hit {
            Click::Navigate(d) => self.navigate(d),
            Click::Page(i) => self.select_page(i),
            Click::Scroll(d) => self.scroll(d),
            Click::Close => self.toggle(),
            Click::Export => self.export(dir),
            Click::Keyframe => self.keyframe(now_ms, source),
            Click::Arm(c) => self.arm_command(c),
            Click::Confirm => self.confirm_command(now_ms, source),
            Click::Target(x, y) => {
                self.touch_target = (x, y);
                self.armed = None;
                self.status = format!("Target {}%, {}%; select Test tap", x / 10, y / 10);
                self.changed();
            }
        }
    }
    pub fn export(&mut self, directory: Option<&Path>) {
        self.changed();
        self.status = match directory
            .ok_or_else(|| std::io::Error::other("No config directory"))
            .and_then(|d| self.write_export(d))
        {
            Ok(path) => format!("Export saved: {}", path.file_name().unwrap_or_default().to_string_lossy()),
            Err(_) => "Export failed (no writable config directory)".into(),
        };
    }
    fn write_export(&self, directory: &Path) -> std::io::Result<PathBuf> {
        use std::io::Write;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_millis();
        let path = directory.join(format!("receiver-lab-{stamp}.json"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path)?;
        serde_json::to_writer_pretty(&mut f, &self.export_json()).map_err(std::io::Error::other)?;
        f.write_all(b"\n")?;
        Ok(path)
    }
    pub fn export_json(&self) -> Value {
        json!({"schema": 3, "sample_interval": "approximately 1 second",
            "events_are_sampled_changes": true,
            "sample_clock":"presentation monotonic milliseconds since session start",
            "protocol_capabilities_current":self.protocol_current,
            "protocol_capabilities":self.protocol.as_ref().map(|p| &p.rows),
            "protocol_events_clock":"receiver lifetime monotonic milliseconds",
            "protocol_events":self.protocol_events.iter().map(|e|json!({"sequence":e.sequence,"elapsed_ms":e.elapsed_ms,"kind":e.kind})).collect::<Vec<_>>(),
            "samples": self.history.iter().map(sample_json).collect::<Vec<_>>(),
            "events": self.events.iter().map(|e| json!({"elapsed_ms": e.elapsed_ms,"kind": e.kind})).collect::<Vec<_>>()})
    }
}
fn sample_json(s: &Sample) -> Value {
    let mut v = json!({"elapsed_ms": s.elapsed_ms, "backend":s.backend, "presented_fps":s.presented_fps, "decoded_fps":s.decoded_fps,
        "mean_decode_ms":s.mean_decode_ms,"max_decode_ms":s.max_decode_ms,"max_late_ms":s.max_late_ms,
        "raster":s.raster,"codec_errors":s.codec_errors,"requested_display":s.desired});
    let o = v.as_object_mut().unwrap();
    o.insert("source".into(), s.source.map(|d| json!({"received":d.video_received,"accepted":d.video_accepted,"keyframes":d.video_keyframes,
            "nals":d.video_nals,"bytes":d.video_bytes,"oversized":d.video_oversized,"stale":d.video_stale,
            "generation_changes":d.video_generation_changes,
            "queue_depth":d.video_queue_depth,"queue_bytes":d.video_queue_bytes,"queue_oldest_us":d.video_queue_oldest_us,
            "queue_pts_span_us":d.video_queue_pts_span_us,"queue_popped":d.video_queue_popped,
            "queue_residence_us":d.video_queue_residence_us,"queue_residence_max_us":d.video_queue_residence_max_us,
            "overflows":d.video_overflows,"awaiting_keyframe":d.video_awaiting_keyframe,"invalid_timestamps":d.video_invalid_timestamps,
            "pcm_main_short_frames":d.main_pcm_short_frames,"pcm_alt_short_frames":d.alt_pcm_short_frames,"pcm_lock_misses":d.pcm_lock_misses,
            "pcm_main_underrun_events":d.main_pcm_underrun_events,"pcm_alt_underrun_events":d.alt_pcm_underrun_events,
            "main_ring_readable_samples":d.main_ring_readable_samples,"alt_ring_readable_samples":d.alt_ring_readable_samples,
            "main_ring_capacity_samples":d.main_ring_capacity_samples,"alt_ring_capacity_samples":d.alt_ring_capacity_samples,
            "main_ring_overflow_samples":d.main_ring_overflow_samples,"alt_ring_overflow_samples":d.alt_ring_overflow_samples,
            "main_recovery_skipped_samples":d.main_recovery_skipped_samples,"alt_recovery_skipped_samples":d.alt_recovery_skipped_samples})).unwrap_or(Value::Null));
    o.insert("pacing".into(), s.pacing.map(|p| json!({"decode_samples":p.decode_samples,"decode_lead_mean_ms":p.decode_lead_mean_ms,"decode_lead_max_ms":p.decode_lead_max_ms,
            "decoded_wait_mean_ms":p.decoded_wait_mean_ms,"decoded_wait_max_ms":p.decoded_wait_max_ms,
            "submit_late_mean_ms":p.submit_late_mean_ms,"submit_late_max_ms":p.submit_late_max_ms,
            "interval_error_mean_ms":p.interval_error_mean_ms,"interval_error_max_ms":p.interval_error_max_ms,
            "update_call_mean_ms":p.update_call_mean_ms,"update_call_max_ms":p.update_call_max_ms,
            "fresh":p.fresh,"late_over_period":p.late_over_period,"blocked_ticks":p.blocked_ticks,"redraws":p.redraws})).unwrap_or(Value::Null));
    o.insert("decoder".into(), s.decoder.map(|d| json!({"outputs":d.outputs,"gpu_surfaces":d.gpu_surfaces,"decode_us":d.decode_us,"decode_max_us":d.decode_max_us,
            "copy_us":d.copy_us,"copy_max_us":d.copy_max_us,"buffered":d.buffered,"ready":d.ready})).unwrap_or(Value::Null));
    o.insert("session".into(), s.session.map(|x| {
        let mut sv = json!({"connected":x.connected,"screen_owned":x.screen_owned,"screen_configured":x.screen_configured,
            "active_display":x.active_display,"main":x.main,"alt":x.alt,"main_owned":x.main_owned,"alt_owned":x.alt_owned,
            "microphone_enabled":x.microphone_enabled,"microphone_negotiated":x.microphone_negotiated,"generation":x.generation,
            "reconnect_required":x.reconnect_required,"input":{"single_touch":x.input.single_touch,"knob":x.input.knob,"media":x.input.media}});
        sv.as_object_mut().unwrap().insert("advertised".into(), x.advertised.map(|a| json!({"display":a.display,"displays":a.displays,
                "hid_devices":a.hid_devices,"audio_input_rows":a.audio_input_rows,"audio_output_rows":a.audio_output_rows,
                "audio_latency_rows":a.audio_latency_rows})).unwrap_or(Value::Null));
        sv
    }).unwrap_or(Value::Null));
    v
}

/// Split a diagnostic value on character boundaries, preferring whitespace
/// and separators. Every character stays inspectable; no hidden suffix.
fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + width).min(chars.len());
        let split = if end < chars.len() {
            (start + 1..end)
                .rev()
                .find(|&i| chars[i - 1].is_whitespace() || matches!(chars[i - 1], ',' | '|' | '/'))
                .unwrap_or(end)
        } else {
            end
        };
        out.push(chars[start..split].iter().collect::<String>());
        start = split;
    }
    out
}
#[cfg(feature = "desktop")]
mod render {
    use super::*;
    const BG: u32 = 0x101923;
    const CARD: u32 = 0x1b2937;
    const TEXT: u32 = 0xe5edf5;
    const MUTED: u32 = 0x9db3c6;
    const ACCENT: u32 = 0x55d9bf;
    fn rect(b: &mut [u32], w: usize, h: usize, x: usize, y: usize, rw: usize, rh: usize, c: u32) {
        for py in y.min(h)..y.saturating_add(rh).min(h) {
            b[py * w + x.min(w)..py * w + x.saturating_add(rw).min(w)].fill(c);
        }
    }
    fn text(b: &mut [u32], w: usize, h: usize, x: usize, y: usize, s: &str, scale: usize, c: u32) {
        for (i, ch) in s.chars().enumerate() {
            let xx = x + i * 6 * scale;
            if xx + 5 * scale > w {
                break;
            }
            for (dy, bits) in crate::ui::glyph(ch.to_ascii_uppercase()).iter().enumerate() {
                for dx in 0..5 {
                    if bits & (1 << (4 - dx)) != 0 {
                        rect(b, w, h, xx + dx * scale, y + dy * scale, scale, scale, c);
                    }
                }
            }
        }
    }
    fn display(d: Option<(u16, u16, u32)>) -> String {
        d.map(|(w, h, f)| format!("{w}x{h} @ {f} FPS max"))
            .unwrap_or_else(|| "Not confirmed".into())
    }
    fn audio(a: Option<(u32, u16, bool)>) -> String {
        a.map(|(r, c, p)| format!("{r} Hz / {c} ch / {}", if p { "playing" } else { "idle" }))
            .unwrap_or_else(|| "No stream".into())
    }
    impl Lab {
        pub fn render(&mut self, b: &mut [u32], w: usize, h: usize) {
            if w.checked_mul(h) != Some(b.len()) {
                return;
            }
            b.fill(BG);
            if w < 280 || h < 220 {
                return;
            }
            let Some(l) = Layout::new(w, h) else {
                return;
            };
            let (scale, m, line) = (l.scale, l.m, l.line);
            let page = Page::ALL[self.page];
            text(
                b,
                w,
                h,
                m,
                m,
                &format!("RECEIVER LAB / {} ({}/{})", page.name(), self.page + 1, Page::ALL.len()),
                scale,
                ACCENT,
            );
            for (i, label) in ["HOME", "VIDEO", "AUDIO", "CAPS", "EVENT", "INPUT", "CTRL"]
                .into_iter()
                .enumerate()
            {
                let (a, z) = l.tab(i);
                rect(
                    b,
                    w,
                    h,
                    a,
                    m + line,
                    z - a - 1,
                    line - 2,
                    if i == self.page { 0x365a50 } else { CARD },
                );
                text(
                    b,
                    w,
                    h,
                    a + scale,
                    m + line + scale * 3,
                    label,
                    scale,
                    if i == self.page { ACCENT } else { TEXT },
                );
            }
            for (i, label) in ["< PREV", "NEXT >", "UP", "DOWN", "CLOSE"]
                .into_iter()
                .enumerate()
            {
                let (a, z) = l.nav(i);
                rect(b, w, h, a, m + 2 * line, z - a - 1, line - 2, CARD);
                text(b, w, h, a + scale, m + 2 * line + scale * 3, label, scale, TEXT);
            }
            if self.view_area_editor.is_some() {
                text(b, w, h, m, m + 3 * line, &self.view_area_status_text(), scale, TEXT);
            }
            let s = self.history.back().copied().unwrap_or_default();
            let x = s.session.unwrap_or_default();
            let d = s.source;
            let mut rows: Vec<(String, String)> = Vec::new();
            let mut row = |label: &str, value: String| rows.push((label.into(), value));
            match page {
                Page::Overview => {
                    row(
                        "Session",
                        if s.session.is_none() {
                            "Unknown"
                        } else if x.connected {
                            "Connected"
                        } else {
                            "Disconnected"
                        }
                        .into(),
                    );
                    row("Projection FPS", format!("{:.1} (lab replaces video)", s.presented_fps));
                    row("Decoder FPS", format!("{:.1}", s.decoded_fps));
                    row("Backend", s.backend.into());
                    row("Active display", display(x.active_display));
                    row(
                        "Microphone",
                        if s.session.is_none() {
                            "Unknown"
                        } else if x.microphone_negotiated {
                            "Negotiated"
                        } else if x.microphone_enabled {
                            "Enabled / idle"
                        } else {
                            "Off"
                        }
                        .into(),
                    );
                    row(
                        "Queue",
                        d.map(|a| format!("{} frames", a.video_queue_depth))
                            .unwrap_or("Unavailable".into()),
                    );
                }
                Page::Video => {
                    row(
                        "Decoded raster",
                        s.raster
                            .map(|(w, h)| format!("{w}x{h}"))
                            .unwrap_or("Unknown".into()),
                    );
                    row("Decode mean / max", format!("{:.2} / {:.2} ms", s.mean_decode_ms, s.max_decode_ms));
                    row("Max late", format!("{:.2} ms", s.max_late_ms));
                    row("Codec errors", s.codec_errors.to_string());
                    if let Some(d) = d {
                        row("Queue depth / bytes", format!("{} / {}", d.video_queue_depth, d.video_queue_bytes));
                        row(
                            "Oldest / PTS span",
                            format!(
                                "{:.1} / {:.1} ms",
                                d.video_queue_oldest_us as f64 / 1000.,
                                d.video_queue_pts_span_us as f64 / 1000.
                            ),
                        );
                        row(
                            "Overflows / invalid PTS",
                            format!("{} / {}", d.video_overflows, d.video_invalid_timestamps),
                        );
                        row("Received / accepted", format!("{} / {}", d.video_received, d.video_accepted));
                    } else {
                        row("Source", "Unavailable".into());
                    }
                }
                Page::Audio => {
                    if s.session.is_none() {
                        row("Session snapshot", "Unavailable / busy".into());
                    } else {
                        row("Main stream", audio(x.main));
                        row("Alt stream", audio(x.alt));
                        row("Main / alt owned", format!("{} / {}", x.main_owned, x.alt_owned));
                        row(
                            "Mic permission / lease",
                            format!("{} / {}", x.microphone_enabled, x.microphone_negotiated),
                        );
                    }
                    if let Some(d) = d {
                        row("Main PCM short frames", d.main_pcm_short_frames.to_string());
                        row("Alt PCM short frames", d.alt_pcm_short_frames.to_string());
                        row("Main PCM underrun events", d.main_pcm_underrun_events.to_string());
                        row("Alt PCM underrun events", d.alt_pcm_underrun_events.to_string());
                        row("PCM lock misses", d.pcm_lock_misses.to_string());
                        row("Main ring readable/cap/ovf", format!("{}/{}/{}", d.main_ring_readable_samples, d.main_ring_capacity_samples, d.main_ring_overflow_samples));
                        row("Recovery skipped samples (main/alt)", format!("{}/{}", d.main_recovery_skipped_samples, d.alt_recovery_skipped_samples));
                        row("Alt ring readable/cap/ovf", format!("{}/{}/{}", d.alt_ring_readable_samples, d.alt_ring_capacity_samples, d.alt_ring_overflow_samples));
                    }
                }
                Page::Capabilities => {
                    row("Requested", display(s.desired));
                    row("Advertised", display(x.advertised.map(|a| a.display)));
                    row("Active", display(x.active_display));
                    if let Some(a) = x.advertised {
                        row("Display / HID count", format!("{} / {}", a.displays, a.hid_devices));
                        row(
                            "Audio input / output rows",
                            format!("{} / {}", a.audio_input_rows, a.audio_output_rows),
                        );
                        row("Audio latency rows", a.audio_latency_rows.to_string());
                    } else {
                        row("Capabilities", "Not observed".into());
                    }
                    if !self.protocol_current {
                        row("Snapshot", "Unavailable; retained fields are historical".into());
                    }
                    if let Some(details) = &self.protocol {
                        for (label, value) in &details.rows {
                            row(label, value.clone());
                        }
                    }
                    row(
                        "Reconnect pending",
                        s.session
                            .map(|v| v.reconnect_required.to_string())
                            .unwrap_or("Unknown".into()),
                    );
                }
                Page::Events => {
                    for e in self.protocol_events.iter().rev() {
                        row(&format!("RX {:.2}s", e.elapsed_ms as f64 / 1000.), e.kind.into());
                    }
                    for e in self.events.iter().rev() {
                        row(&format!("UI {:.1}s", e.elapsed_ms as f64 / 1000.), e.kind.into());
                    }
                    if rows.is_empty() {
                        rows.push(("Events".into(), "No sampled changes".into()));
                    }
                }
                Page::Inputs => {}
                Page::Controls => {
                    row("F6: Request keyframe", "Live / explicit / rate limited".into());
                    row("F3: Day mode", "Select then Enter".into());
                    row("F4: Night mode", "Select then Enter".into());
                    row("F5: Limited UI on", "Select then Enter".into());
                    row("F7: Limited UI off", "Select then Enter".into());
                    row("F1: Settings", "Display changes require reconnect".into());
                    row("F8: Export JSON", "Local / sanitized".into());
                    row("Touch & other inputs", "Projection only; hidden here".into());
                    row("Other protocol commands", "Not implemented".into());
                }
            }
            if page == Page::Inputs {
                for i in 0..=InputAction::ALL.len() {
                    let (x, y, bw, bh) = l.input_button(i);
                    if y + bh > l.footer {
                        continue;
                    }
                    let (label, enabled) = if i == InputAction::ALL.len() {
                        ("SEND", self.armed.is_some())
                    } else {
                        let a = InputAction::ALL[i];
                        (a.label(), self.input_available(a))
                    };
                    let selected = i < InputAction::ALL.len()
                        && self
                            .armed
                            .is_some_and(|(c, _)| c == Command::Input(InputAction::ALL[i]));
                    rect(b, w, h, x, y, bw - 2, bh - 2, if selected { 0x365a50 } else { CARD });
                    text(
                        b,
                        w,
                        h,
                        x + scale * 2,
                        y + scale * 3,
                        label,
                        scale,
                        if enabled { TEXT } else { MUTED },
                    );
                }
                let caps = self.input_caps();
                let y = l.y0 + 5 * line;
                text(
                    b,
                    w,
                    h,
                    m,
                    y,
                    &format!(
                        "KNOB: {} / MEDIA: {}",
                        if caps.knob { "ADVERTISED" } else { "UNAVAILABLE" },
                        if caps.media { "ADVERTISED" } else { "UNAVAILABLE" }
                    ),
                    scale,
                    MUTED,
                );
                text(b, w, h, m, y + line, "TEXT KEYBOARD / MULTITOUCH: NOT TESTED HERE", scale, MUTED);
                text(
                    b,
                    w,
                    h,
                    m,
                    l.footer,
                    if self.status.is_empty() {
                        "Select input then SEND or Enter"
                    } else {
                        &self.status
                    },
                    scale,
                    ACCENT,
                );
                text(b, w, h, m, l.footer + line, "PARKED BENCH ONLY / NO HID ACK", scale, MUTED);
                return;
            }
            if page == Page::Controls {
                for (i, label) in [
                    "F6 KEYFRAME",
                    "F8 EXPORT",
                    "F3 DAY",
                    "F4 NIGHT",
                    "F5 LIMIT UI",
                    "F7 RESTORE UI",
                    "F9 TEST TAP",
                    "ENTER SEND",
                ]
                .into_iter()
                .enumerate()
                {
                    let (x, y, bw, bh) = l.control(i);
                    if y + bh > l.footer {
                        continue;
                    }
                    rect(
                        b,
                        w,
                        h,
                        x,
                        y,
                        bw - 2,
                        bh - 2,
                        if i == 7 && self.armed.is_some() { 0x365a50 } else { CARD },
                    );
                    text(b, w, h, x + scale * 2, y + scale * 3, label, scale, TEXT);
                }
                let (x, y, bw, bh) = l.target_rect();
                if bh >= scale * 8 {
                    text(b, w, h, m, y - line, "PARKED BENCH / SELECT TAP TARGET", scale, MUTED);
                    rect(b, w, h, x, y, bw, bh, CARD);
                    for i in 1..3 {
                        rect(b, w, h, x + i * bw / 3, y, 1, bh, MUTED);
                        rect(b, w, h, x, y + i * bh / 3, bw, 1, MUTED);
                    }
                    let tx = x + bw * usize::from(self.touch_target.0) / 1000;
                    let ty = y + bh * usize::from(self.touch_target.1) / 1000;
                    rect(b, w, h, tx.saturating_sub(scale * 3), ty, scale * 6, scale, ACCENT);
                    rect(b, w, h, tx, ty.saturating_sub(scale * 3), scale, scale * 6, ACCENT);
                }
                text(
                    b,
                    w,
                    h,
                    m,
                    l.footer,
                    if self.status.is_empty() {
                        "Select a command then Enter / send"
                    } else {
                        &self.status
                    },
                    scale,
                    ACCENT,
                );
                text(
                    b,
                    w,
                    h,
                    m,
                    l.footer + line,
                    "HID target is schematic; check phone UI first",
                    scale,
                    MUTED,
                );
                return;
            }
            let y0 = l.y0;
            let footer = l.footer;
            let graph_h = if page == Page::Overview && h >= 400 { h / 5 } else { 0 };
            let available = footer.saturating_sub(y0 + graph_h);
            let shown_rows = (available / line).max(1);
            let x_label = m + scale * 3;
            let x_value = w * 2 / 5;
            let label_chars = x_value.saturating_sub(x_label + scale) / (6 * scale);
            let value_chars = w.saturating_sub(x_value + m) / (6 * scale);
            let mut lines = Vec::new();
            for (label, value) in rows {
                let labels = wrap_text(&label, label_chars);
                let values = wrap_text(&value, value_chars);
                for i in 0..labels.len().max(values.len()) {
                    lines.push((
                        labels.get(i).cloned().unwrap_or_default(),
                        values.get(i).cloned().unwrap_or_default(),
                    ));
                }
            }
            self.offset = self.offset.min(lines.len().saturating_sub(shown_rows));
            for (i, (label, value)) in lines.iter().skip(self.offset).take(shown_rows).enumerate() {
                let y = y0 + i * line;
                rect(b, w, h, m, y, w.saturating_sub(2 * m), line - scale * 2, CARD);
                text(b, w, h, x_label, y + scale * 3, label, scale, MUTED);
                text(b, w, h, x_value, y + scale * 3, value, scale, TEXT);
            }
            if graph_h > 0 {
                let y = footer - graph_h;
                text(b, w, h, m, y, "DECODE FPS / LAST 120 SAMPLES", scale, MUTED);
                let gh = graph_h.saturating_sub(line);
                let gw = w.saturating_sub(2 * m);
                let top = y + line;
                rect(b, w, h, m, top, gw, gh, CARD);
                let peak = self
                    .history
                    .iter()
                    .map(|s| s.decoded_fps)
                    .fold(1.0f64, f64::max);
                for (i, s) in self.history.iter().enumerate() {
                    let a = m + i * gw / HISTORY;
                    let z = m + (i + 1) * gw / HISTORY;
                    let bh = (s.decoded_fps.max(0.) / peak * gh as f64) as usize;
                    rect(
                        b,
                        w,
                        h,
                        a,
                        top + gh.saturating_sub(bh),
                        z.saturating_sub(a).saturating_sub(1).max(1),
                        bh,
                        ACCENT,
                    );
                }
            }
            text(
                b,
                w,
                h,
                m,
                footer,
                if self.status.is_empty() {
                    "F2 close / F1 settings / F8 export / UP-DOWN scroll"
                } else {
                    &self.status
                },
                scale,
                ACCENT,
            );
            text(
                b,
                w,
                h,
                m,
                footer + line,
                "1s sampled diagnostics / no media or identifiers",
                scale,
                MUTED,
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeline_is_bounded_ordered_and_filterable() {
        let mut timeline = Timeline::default();
        assert_eq!(timeline.push(10, TimelineDirection::Incoming, TimelineCategory::Rtsp, "SETUP observed"), 0);
        assert_eq!(timeline.push(20, TimelineDirection::Outgoing, TimelineCategory::Iap2, "session requested"), 1);
        assert_eq!(timeline.push(30, TimelineDirection::Local, TimelineCategory::Diagnostic, "decoder ready"), 2);

        let filter = TimelineFilter {
            direction: Some(TimelineDirection::Incoming),
            category: Some(TimelineCategory::Rtsp),
        };
        let matches: Vec<_> = timeline.search("setup", filter).collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].sequence, 0);
        assert!(timeline.search("absent", TimelineFilter::default()).next().is_none());
        assert_eq!(
            timeline
                .search("", TimelineFilter::default())
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        for n in 3..(TIMELINE_CAPACITY as u64 + 3) {
            timeline.push(n * 10, TimelineDirection::Local, TimelineCategory::Diagnostic, "sampled");
        }
        let entries: Vec<_> = timeline.entries().collect();
        assert_eq!(entries.len(), TIMELINE_CAPACITY);
        assert_eq!(entries.first().unwrap().sequence, 3);
        assert_eq!(entries.last().unwrap().sequence, TIMELINE_CAPACITY as u64 + 2);
    }
    #[test]
    fn lab_edits_and_reports_staged_view_areas() {
        let mut lab = Lab::default();
        assert!(lab.ensure_view_area_editor(800, 480));
        assert!(lab.view_area_duplicate());
        assert!(lab.view_area_rename("Navigation"));
        assert!(lab.view_area_move(100, 80));
        assert!(lab.view_area_resize(300, 200));
        assert!(lab.view_area_set_safe_insets(crate::view_area_editor::SafeAreaInsets { top: 20, right: 20, bottom: 20, left: 20 }));
        assert_eq!(lab.view_area_coordinates(), Some((100, 80, 300, 200)));
        assert!(lab.view_area_validation_ok());
        assert!(lab.view_area_status_text().contains("coords=100x80+300x200"));
        assert!(lab.view_area_status_text().contains("valid"));
        assert!(!lab.view_area_move(799, 80));
        assert!(!lab.view_area_resize(0, 200));
        assert!(lab.view_area_validation_ok());
        assert!(lab.view_area_delete());
        assert_eq!(lab.view_area_coordinates(), Some((0, 0, 800, 480)));
    }
    #[test]
    fn history_is_bounded_and_export_is_typed() {
        let mut lab = Lab::default();
        for n in 0..200 {
            lab.sample(Sample {
                elapsed_ms: n * 1000,
                session: Some(Session {
                    connected: n % 2 == 0,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let v = lab.export_json();
        assert_eq!(v["schema"], 3);
        assert_eq!(v["sample_clock"], "presentation monotonic milliseconds since session start");
        assert_eq!(v["samples"].as_array().unwrap().len(), HISTORY);
        assert_eq!(v["events"].as_array().unwrap().len(), EVENTS);
        assert_eq!(v["samples"][0]["elapsed_ms"], 80000);
        assert_eq!(v["events_are_sampled_changes"], true);
        // New fields are present (null when not sampled) so exports are self-describing.
        let s0 = &v["samples"][0];
        assert!(s0.get("pacing").is_some());
        assert!(s0.get("decoder").is_some());
        assert!(s0["pacing"].is_null());
        assert!(s0["decoder"].is_null());

        // Populated sample exports existing counters that were previously dropped.
        let mut lab2 = Lab::default();
        lab2.sample(Sample {
            elapsed_ms: 42,
            source: Some(SourceDiagnostics {
                video_received: 10, video_accepted: 9, video_keyframes: 2,
                video_nals: 11, video_bytes: 2048, video_oversized: 1, video_stale: 3,
                video_generation_changes: 4, video_queue_popped: 7, video_queue_residence_us: 9000,
                ..Default::default()
            }),
            pacing: Some(PacingSnapshot { decode_samples: 5, fresh: 4, ..Default::default() }),
            decoder: Some(DecoderSnapshot { outputs: 6, buffered: 1, ..Default::default() }),
            ..Default::default()
        });
        let mut lab_software = Lab::default();
        lab_software.sample(Sample { elapsed_ms: 41, decoder: None, ..Default::default() });
        assert!(lab_software.export_json()["samples"][0]["decoder"].is_null());
        let v2 = lab2.export_json();
        let src = &v2["samples"][0]["source"];
        assert_eq!(src["bytes"], 2048);
        assert_eq!(src["nals"], 11);
        assert_eq!(src["oversized"], 1);
        assert_eq!(src["stale"], 3);
        assert_eq!(src["generation_changes"], 4);
        assert_eq!(src["queue_popped"], 7);
        assert_eq!(src["queue_residence_us"], 9000);
        assert_eq!(v2["samples"][0]["pacing"]["decode_samples"], 5);
        assert_eq!(v2["samples"][0]["pacing"]["fresh"], 4);
        assert_eq!(v2["samples"][0]["decoder"]["outputs"], 6);
        assert_eq!(v2["samples"][0]["decoder"]["buffered"], 1);
    }
    #[test]
    fn commands_require_visible_controls_and_a_generation() {
        let mut lab = Lab::default();
        lab.navigate(-1);
        lab.arm_command(Command::DayMode);
        assert!(lab.armed.is_none());
        lab.toggle();
        lab.arm_command(Command::NightMode);
        assert!(lab.armed.is_none());
        lab.sample(Sample {
            session: Some(Session {
                generation: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        });
        lab.arm_command(Command::NightMode);
        assert_eq!(lab.armed, Some((Command::NightMode, 7)));
        lab.navigate(1);
        assert!(lab.armed.is_none());
    }
    #[test]
    fn receipt_is_terminal_and_mouse_hits_controls() {
        let r = Receipt::default();
        assert_eq!(r.outcome(), Outcome::Pending);
        r.complete(Outcome::Accepted);
        r.complete(Outcome::Rejected);
        assert_eq!(r.outcome(), Outcome::Accepted);
        let mut lab = Lab::default();
        lab.toggle();
        lab.navigate(-1);
        let l = Layout::new(800, 480).unwrap();
        let (x, y, _, _) = l.control(7);
        assert_eq!(lab.hit(800, 480, x + 1, y + 1), Some(Click::Confirm));
        let (x, y, w, h) = l.target_rect();
        assert_eq!(
            lab.hit(800, 480, x + w / 2, y + h / 2),
            Some(Click::Target(((w / 2) * 1000 / w) as u16, ((h / 2) * 1000 / h) as u16))
        );
        lab.toggle();
        assert_eq!(lab.hit(800, 480, x + 1, y + 1), None);
    }
    #[test]
    fn input_buttons_require_advertisement_and_emit_neutral_pulses() {
        let mut lab = Lab::default();
        lab.toggle();
        lab.navigate(-2);
        lab.arm_command(Command::Input(InputAction::Select));
        assert!(lab.armed.is_none());
        lab.sample(Sample {
            session: Some(Session {
                generation: Some(5),
                input: InputCapabilities {
                    knob: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        });
        lab.arm_command(Command::Input(InputAction::Select));
        assert_eq!(lab.armed, Some((Command::Input(InputAction::Select), 5)));
        lab.arm_command(Command::Input(InputAction::PlayPause));
        assert!(lab.armed.is_none());
        assert_eq!(InputAction::RotateLeft.pulse(), InputPulse::Knob([0, 0, 0, 255], [0; 4]));
        assert_eq!(InputAction::Next.pulse(), InputPulse::Media([4], [0]));
    }
    #[test]
    fn observation_is_coherent_and_missing_is_explicit() {
        let mut lab = Lab::default();
        let protocol = std::sync::Arc::new(ProtocolDetails {
            rows: vec![("field".into(), "value".into())],
        });
        assert!(
            lab.observe(Some(Observation {
                session: Session {
                    connected: true,
                    ..Default::default()
                },
                protocol: Some(protocol),
                events: vec![]
            }))
            .unwrap()
            .connected
        );
        assert!(
            lab.export_json()["protocol_capabilities_current"]
                .as_bool()
                .unwrap()
        );
        assert!(lab.observe(None).is_none());
        assert!(
            !lab.export_json()["protocol_capabilities_current"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(lab.export_json()["protocol_capabilities"][0][1], "value");
        lab.observe(Some(Observation {
            session: Session::default(),
            protocol: None,
            events: vec![],
        }));
        assert!(lab.export_json()["protocol_capabilities"].is_null());
    }
    #[test]
    fn wrapping_preserves_complete_values_and_tabs_are_direct() {
        let v = "PCM_48000_STEREO | OPUS_24000_MONO / test";
        let parts = wrap_text(v, 9);
        assert_eq!(parts.concat(), v);
        assert!(parts.iter().all(|p| p.chars().count() <= 9));
        let mut lab = Lab::default();
        lab.toggle();
        let l = Layout::new(800, 480).unwrap();
        let (a, b) = l.tab(5);
        assert_eq!(lab.hit(800, 480, (a + b) / 2, l.m + l.line + 1), Some(Click::Page(5)));
        lab.select_page(5);
        assert!(lab.inputs_page());
    }
    #[test]
    fn missing_snapshot_does_not_invent_disconnect() {
        let mut lab = Lab::default();
        lab.sample(Sample {
            session: Some(Session {
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        lab.sample(Sample::default());
        assert!(lab.events.is_empty());
        assert!(lab.export_json()["samples"][1]["session"].is_null());
    }
    #[test]
    fn navigation_wraps_and_export_does_not_overwrite() {
        let mut lab = Lab::default();
        lab.navigate(-1);
        assert!(lab.controls_page());
        lab.navigate(1);
        assert!(!lab.controls_page());
        let dir = std::env::temp_dir().join(format!("catplay-lab-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = lab.write_export(&dir).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"schema\"")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(feature = "desktop")]
    #[test]
    fn render_all_pages_small_and_large() {
        let mut lab = Lab::default();
        lab.toggle();
        for (w, h) in [(320, 240), (800, 480), (1280, 720)] {
            let mut b = vec![0; w * h];
            for _ in 0..Page::ALL.len() {
                lab.render(&mut b, w, h);
                assert!(b.iter().any(|&p| p != 0));
                lab.navigate(1);
            }
        }
    }
}
