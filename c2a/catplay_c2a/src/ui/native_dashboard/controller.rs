// Session-scoped admission and input routing. Experimental: full main display,
// one unambiguous supported HID device, and timestamped input only.
//
// Device selection: a candidate is bound to the main display, has a UUID unique
// among all HID devices and has a supported descriptor. A sole candidate wins.
// Several candidates are narrowed to the display's declared input kind (touch or
// knob), and exactly one must remain. Names and list order never break a tie.
use super::{
    designer::{Designer, DesignerView},
    hid::Decoder,
    layout::{Geometry, Rect},
    menu::{Context, Event, Input, Menu, Owner},
    phones::{Ctx, Outcome, Picker, PhonesView},
    presentation::{DETAIL, PhoneState, Status, View},
};
use crate::{
    layout_config,
    phone_picker::{PhoneAction, Snapshot},
};
use catplay_carplay::msg::{Display, DisplayFeature, HidDevice, PrimaryInputDevice, StreamType};
use catplay_fb::{
    layout_designer::{Outcome as DesignerOutcome, Preset},
    split_screen::SplitConfig,
};
use log::warn;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// Pairing buttons in the 1000x1000 normalized layout. At 800x480 each is
/// 336x125 px. Cancel is left, Pair is right.
pub const PAIR_CANCEL: Rect = Rect {
    x: 60,
    y: 700,
    w: 420,
    h: 260,
};
pub const PAIR_CONFIRM: Rect = Rect {
    x: 520,
    y: 700,
    w: 420,
    h: 260,
};

/// "Back to CatPlay" on the post-confirmation setup guidance screen.
pub const SETUP_BACK: Rect = Rect {
    x: 60,
    y: 820,
    w: 880,
    h: 150,
};

/// Session-home buttons in the 1000x1000 normalized layout: three page rows
/// (704x72 px at 800x480) above Resume and Back to car side by side (344x101 px).
pub const SESSION_CONNECTIONS: Rect = Rect {
    x: 60,
    y: 200,
    w: 880,
    h: 150,
};
pub const SESSION_DIAGNOSTICS: Rect = Rect {
    x: 60,
    y: 370,
    w: 880,
    h: 150,
};
pub const SESSION_ABOUT: Rect = Rect {
    x: 60,
    y: 540,
    w: 880,
    h: 150,
};
pub const SESSION_RESUME: Rect = Rect {
    x: 60,
    y: 730,
    w: 430,
    h: 210,
};
pub const SESSION_BACK_TO_CAR: Rect = Rect {
    x: 510,
    y: 730,
    w: 430,
    h: 210,
};

/// What the driver chose on the session home screen that leaves it. Single use.
/// Opening a page is local to the controller and never reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    Resume,
    BackToCar,
}

/// The session home buttons, in knob order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionButton {
    Connections,
    Diagnostics,
    About,
    Resume,
    BackToCar,
}

impl SessionButton {
    pub const ALL: [SessionButton; 5] = [
        SessionButton::Connections,
        SessionButton::Diagnostics,
        SessionButton::About,
        SessionButton::Resume,
        SessionButton::BackToCar,
    ];
    pub const fn bounds(self) -> Rect {
        match self {
            SessionButton::Connections => SESSION_CONNECTIONS,
            SessionButton::Diagnostics => SESSION_DIAGNOSTICS,
            SessionButton::About => SESSION_ABOUT,
            SessionButton::Resume => SESSION_RESUME,
            SessionButton::BackToCar => SESSION_BACK_TO_CAR,
        }
    }
    /// Position in `ALL`. The page buttons share it with the dashboard menu rows.
    pub const fn index(self) -> usize {
        match self {
            SessionButton::Connections => 0,
            SessionButton::Diagnostics => 1,
            SessionButton::About => 2,
            SessionButton::Resume => 3,
            SessionButton::BackToCar => 4,
        }
    }
    fn step(self, forward: bool) -> Self {
        let n = Self::ALL.len();
        Self::ALL[(self.index() + if forward { 1 } else { n - 1 }) % n]
    }
    fn at(x: u16, y: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.bounds().contains(x, y))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionView {
    pub focus: SessionButton,
    /// Shown on the Connections row.
    pub phone: PhoneState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionScreen {
    Home(SessionView),
    /// A dashboard page opened from the session home.
    Page(View),
}

struct Session {
    focus: SessionButton,
    pressed: Option<SessionButton>,
    visible: Option<SessionView>,
    visible_since: Option<Instant>,
    // Page sub-mode.
    menu: bool,
    menu_visible: Option<View>,
    menu_visible_since: Option<Instant>,
    menu_page_since: Option<Instant>,
}

/// Why negotiation failed. Carries only counts and fixed strings so that it is
/// safe to log: no UUIDs, names, serials or descriptor bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Display(&'static str),
    TooManyHidDevices { total: usize },
    NoSupportedHid(HidCounts),
    AmbiguousHid { counts: HidCounts, preferred: Option<InputKind> },
}

/// Each count is a subset of the one before; `touch + knob` are the candidates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HidCounts {
    pub total: usize,
    pub on_display: usize,
    pub unique_uuid: usize,
    pub touch: usize,
    pub knob: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Touch,
    Knob,
}

/// `primary_input_device` wins when it names a kind. Legacy head units omit it
/// or report unknown, so fall back to the features if they name only one kind.
fn preferred_input(display: &Display) -> Option<InputKind> {
    match display.primary_input_device {
        Some(PrimaryInputDevice::TouchScreen) => Some(InputKind::Touch),
        Some(PrimaryInputDevice::Knob) => Some(InputKind::Knob),
        Some(PrimaryInputDevice::Touchpad) => None,
        Some(PrimaryInputDevice::Unknown) | None => {
            let touch = display
                .features
                .intersects(DisplayFeature::HIGHFI_TOUCH | DisplayFeature::LOWFI_TOUCH);
            match (touch, display.features.contains(DisplayFeature::KNOBS)) {
                (true, false) => Some(InputKind::Touch),
                (false, true) => Some(InputKind::Knob),
                _ => None,
            }
        }
    }
}

pub struct Controller {
    device: HidDevice,
    width: u32,
    height: u32,
    active: Option<Active>,
    epoch: u64,
    status: Status,
    phones: Option<Snapshot>,
    /// Opt-in: offer the layout designer on the idle About page.
    layout_designer: bool,
    /// Last applied layout, handed to the live overlay split runtime on Apply.
    layout: SplitConfig,
    /// Initial layout loaded from `layout_config`, handed once to the overlay
    /// runtime at startup.
    initial_layout: Option<SplitConfig>,
    /// Where Apply saves the layout. `None` keeps it in memory only.
    layout_config: Option<PathBuf>,
    /// Why the last Apply was not saved, shown on the About page.
    layout_error: Option<&'static str>,
    applied_layout: Option<SplitConfig>,
}
struct Active {
    decoder: Decoder,
    menu: Menu,
    context: Context,
    since: Option<Instant>,
    last: Option<Instant>,
    visible: Option<View>,
    visible_since: Option<Instant>,
    page_since: Option<Instant>,
    pairing: Option<u64>,
    /// Setup guidance is on screen: only a dismissal is possible.
    setup: bool,
    setup_pressed: bool,
    confirm_pressed: bool,
    cancel_pressed: bool,
    pair_start_pressed: bool,
    preview_pressed: bool,
    preview_requested: bool,
    session: Option<Session>,
    picker: Option<Picker>,
    /// Knob focus on Connections: the Phone row (true) or Back.
    phone_focus: bool,
    phone_pressed: bool,
    designer: Option<Designer>,
    /// Knob focus on About while the designer is offered.
    about_focus: usize,
    designer_pressed: bool,
}

impl Active {
    /// Opens or closes the picker. Whatever was on the display is gone, so
    /// nothing drawn before counts as seen and the decoder needs fresh input.
    fn set_picker(&mut self, open: bool) {
        self.picker = open.then(Picker::new);
        self.phone_pressed = false;
        self.phone_focus = true;
        self.forget_seen();
    }

    /// Nothing on the display counts as seen and the decoder needs fresh input.
    fn forget_seen(&mut self) {
        self.decoder.cancel();
        self.visible = None;
        self.visible_since = None;
        self.page_since = None;
        if let Some(s) = self.session.as_mut() {
            s.pressed = None;
            s.visible = None;
            s.visible_since = None;
            s.menu_visible = None;
            s.menu_visible_since = None;
            s.menu_page_since = None;
        }
    }

    /// Feeds one decoded input to the open picker.
    fn route_picker(&mut self, snapshot: Option<&Snapshot>, status: Status, input: Input, t: Instant) -> Outcome {
        let Some(snapshot) = snapshot else {
            self.set_picker(false);
            return Outcome::Close;
        };
        let ctx = Ctx {
            snapshot,
            phone: status.phone,
            idle: self.session.is_none(),
            pairing_window: status.kernel_pairing_window,
        };
        let outcome = self.picker.as_mut().map_or(Outcome::Close, |p| p.input(input, t, &ctx));
        if outcome != Outcome::None {
            self.set_picker(false);
        }
        outcome
    }

    fn session_reset_menu_state(&mut self) {
        self.menu = Menu::new(self.context);
        self.decoder.cancel();
        self.visible = None;
        self.visible_since = None;
        self.page_since = None;
    }

    /// Opens the page behind a session-home button. The shared menu is driven
    /// from its Home to that row; its Home is never shown in a session.
    fn session_open_page(&mut self, button: SessionButton) {
        self.session_reset_menu_state();
        let context = self.context;
        for _ in 0..button.index() {
            self.menu.apply(Event { context, input: Input::Next });
        }
        self.menu.apply(Event { context, input: Input::Select });
        if let Some(s) = self.session.as_mut() {
            s.menu = true;
            // Touch can open a page without moving focus first; return to it.
            s.focus = button;
            s.pressed = None;
            s.visible = None;
            s.visible_since = None;
            s.menu_visible = None;
            s.menu_visible_since = None;
            s.menu_page_since = None;
        }
    }

    /// Back on the session home, focused on the button that opened the page.
    fn session_close_page(&mut self) {
        self.session_reset_menu_state();
        if let Some(s) = self.session.as_mut() {
            s.menu = false;
            s.pressed = None;
            s.visible = None;
            s.visible_since = None;
            s.menu_visible = None;
            s.menu_visible_since = None;
            s.menu_page_since = None;
        }
    }
}

impl Controller {
    pub fn negotiate(display: &Display, devices: &[HidDevice]) -> Result<Self, Rejection> {
        let (w, h) = (display.width_pixels, display.height_pixels);
        // The current UI renderer uses full-screen bounds. Never pretend a
        // dynamic/inset/secondary display has that geometry.
        if !matches!(display.stream_type, None | Some(StreamType::Screen)) {
            return Err(Rejection::Display("not the main screen stream"));
        }
        if display.view_areas.is_some() || display.initial_view_area.is_some() {
            return Err(Rejection::Display("view areas declared"));
        }
        if display.uuid.is_empty() || display.uuid.len() > 128 {
            return Err(Rejection::Display("invalid display identifier"));
        }
        if w < 320 || h < 240 || w > 4096 || h > 2160 {
            return Err(Rejection::Display("unsupported resolution"));
        }
        if devices.len() > 64 {
            return Err(Rejection::TooManyHidDevices { total: devices.len() });
        }
        let geometry = Geometry::new(w, h, 0, 0, w, h).ok_or(Rejection::Display("unsupported geometry"))?;
        let context = Context {
            owner: Owner::Dashboard,
            epoch: 0,
            display: 0,
            device: 0,
        };
        let mut counts = HidCounts {
            total: devices.len(),
            ..HidCounts::default()
        };
        let mut candidates = Vec::new();
        for d in devices {
            if d.display_uuid != display.uuid {
                continue;
            }
            counts.on_display += 1;
            if devices.iter().filter(|other| other.uuid == d.uuid).count() != 1 {
                continue;
            }
            counts.unique_uuid += 1;
            let Some(decoder) = Decoder::new(context, &d.uuid, &d.display_uuid, d.hid_descriptor.as_ref(), w, h, geometry) else {
                continue;
            };
            let kind = if decoder.is_touch() {
                counts.touch += 1;
                InputKind::Touch
            } else {
                counts.knob += 1;
                InputKind::Knob
            };
            candidates.push((kind, d));
        }
        let device = match candidates.as_slice() {
            [] => return Err(Rejection::NoSupportedHid(counts)),
            [(_, only)] => (*only).clone(),
            several => {
                let preferred = preferred_input(display);
                let mut narrowed = several.iter().filter(|(kind, _)| Some(*kind) == preferred);
                match (narrowed.next(), narrowed.next()) {
                    (Some((_, d)), None) => (*d).clone(),
                    _ => return Err(Rejection::AmbiguousHid { counts, preferred }),
                }
            }
        };
        Ok(Self {
            device,
            width: w,
            height: h,
            active: None,
            epoch: 0,
            status: Status {
                phone: PhoneState::Disconnected,
                ..Status::default()
            },
            phones: None,
            layout_designer: false,
            layout: SplitConfig::default(),
            initial_layout: None,
            layout_config: None,
            layout_error: None,
            applied_layout: None,
        })
    }

    pub fn enable_layout_designer(&mut self) {
        self.layout_designer = true;
    }

    /// Start from the layout in `path` and save each Apply there.
    pub fn set_layout_config(&mut self, path: PathBuf) {
        self.layout = layout_config::load(&path).unwrap_or_default();
        self.initial_layout = Some(self.layout);
        self.layout_config = Some(path);
    }

    /// The designer screen to draw, if it is open.
    pub fn designer_view(&self) -> Option<DesignerView> {
        Some(self.active.as_ref()?.designer.as_ref()?.view())
    }

    pub fn designer_presented(&mut self, view: &DesignerView, now: Instant) {
        if let Some(a) = self.active.as_mut()
            && let Some(designer) = a.designer.as_mut()
        {
            a.since.get_or_insert(now);
            designer.presented(view, now);
        }
    }

    /// The validated config from the last Apply. Single use.
    pub fn take_applied_layout(&mut self) -> Option<SplitConfig> {
        self.applied_layout.take()
    }

    /// The layout loaded from `layout_config` at startup. Single use.
    pub fn take_initial_layout(&mut self) -> Option<SplitConfig> {
        self.initial_layout.take()
    }
    /// The negotiated input device's uuid, only when it is a supported touch
    /// device (its descriptor decodes as touch). A knob, or a touch device that
    /// lost negotiation, yields `None`.
    pub fn touch_device_uuid(&self) -> Option<&str> {
        let geometry = Geometry::new(self.width, self.height, 0, 0, self.width, self.height)?;
        let context = Context {
            owner: Owner::Dashboard,
            epoch: 0,
            display: 0,
            device: 0,
        };
        let decoder = Decoder::new(
            context,
            &self.device.uuid,
            &self.device.display_uuid,
            self.device.hid_descriptor.as_ref(),
            self.width,
            self.height,
            geometry,
        )?;
        decoder.is_touch().then_some(self.device.uuid.as_str())
    }

    pub fn activate(&mut self) {
        if self.active.is_some() {
            return;
        }
        let Some(epoch) = self.epoch.checked_add(1) else {
            return;
        };
        self.epoch = epoch;
        let context = Context {
            owner: Owner::Dashboard,
            epoch,
            display: 0,
            device: 0,
        };
        let Some(geometry) = Geometry::new(self.width, self.height, 0, 0, self.width, self.height) else {
            return;
        };
        let Some(decoder) = Decoder::new(
            context,
            &self.device.uuid,
            &self.device.display_uuid,
            self.device.hid_descriptor.as_ref(),
            self.width,
            self.height,
            geometry,
        ) else {
            return;
        };
        self.active = Some(Active {
            decoder,
            menu: Menu::new(context),
            context,
            since: None,
            last: None,
            visible: None,
            visible_since: None,
            page_since: None,
            pairing: None,
            setup: false,
            setup_pressed: false,
            confirm_pressed: false,
            cancel_pressed: false,
            pair_start_pressed: false,
            preview_pressed: false,
            preview_requested: false,
            session: None,
            picker: None,
            phone_focus: true,
            phone_pressed: false,
            designer: None,
            about_focus: 0,
            designer_pressed: false,
        });
    }

    /// Enter the session home screen (pages, Resume and Back to car).
    /// Idempotent while already in it. Replaces the menu, never a pairing prompt.
    pub fn activate_session(&mut self) {
        if self.active.as_ref().is_some_and(|a| a.pairing.is_some() || a.setup) {
            return;
        }
        if self.session_engaged() {
            return;
        }
        self.deactivate();
        self.activate();
        if let Some(a) = self.active.as_mut() {
            a.session = Some(Session {
                focus: SessionButton::Resume,
                pressed: None,
                visible: None,
                visible_since: None,
                menu: false,
                menu_visible: None,
                menu_visible_since: None,
                menu_page_since: None,
            });
        }
    }

    pub fn session_engaged(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.session.is_some())
    }

    /// What the session should currently show. Idle-only actions (starting a
    /// pairing window) are never offered inside a session.
    pub fn session_screen(&self) -> Option<SessionScreen> {
        let a = self.active.as_ref()?;
        let s = a.session.as_ref()?;
        if !s.menu {
            return Some(SessionScreen::Home(SessionView {
                focus: s.focus,
                phone: self.status.phone,
            }));
        }
        let (page, focus) = a.menu.view();
        let status = Status {
            kernel_pairing_window: None,
            phones_available: self.phones.is_some(),
            preview_available: false,
            layout_designer: None,
            ..self.status
        };
        let focus = if page == super::menu::Page::Connections && status.phones_available {
            usize::from(!a.phone_focus)
        } else {
            focus
        };
        Some(SessionScreen::Page(View::new(page, focus, status)))
    }

    /// True once the renderer has delivered a session screen to the display.
    #[cfg(test)]
    pub fn setup_was_presented(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.setup && a.since.is_some())
    }

    /// True once the renderer has delivered the current session screen.
    #[cfg(test)]
    pub fn session_was_presented(&self) -> bool {
        let Some(s) = self.active.as_ref().and_then(|a| a.session.as_ref()) else { return false };
        match self.session_screen() {
            Some(SessionScreen::Home(view)) => s.visible == Some(view),
            Some(SessionScreen::Page(view)) => s.menu_visible == Some(view),
            None => false,
        }
    }

    pub fn session_presented(&mut self, screen: SessionScreen, now: Instant) {
        if self.session_screen() != Some(screen) {
            return;
        }
        let Some(a) = self.active.as_mut() else { return };
        a.since.get_or_insert(now);
        let Some(s) = a.session.as_mut() else { return };
        match screen {
            SessionScreen::Home(view) => {
                if s.visible != Some(view) {
                    s.visible_since = Some(now);
                }
                s.visible = Some(view);
            }
            SessionScreen::Page(view) => {
                if s.menu_visible.is_none_or(|old| old.page != view.page) {
                    s.menu_page_since = Some(now);
                }
                if s.menu_visible != Some(view) {
                    s.menu_visible_since = Some(now);
                }
                s.menu_visible = Some(view);
            }
        }
    }

    /// Feed one car HID report while the session is engaged. Returns an exit
    /// action at most once; the session is deactivated when it fires.
    pub fn session_input(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) -> Option<SessionAction> {
        if !self.session_engaged() {
            return None;
        }
        let event = self.decode_input(uuid, report, timestamp, now);
        let screen = self.session_screen();
        let a = self.active.as_mut()?;
        let context = a.context;
        let Some(event) = event else {
            if let Some(s) = a.session.as_mut() {
                s.pressed = None;
            }
            return None;
        };
        let t = timestamp?;
        if a.picker.is_some() {
            a.route_picker(self.phones.as_ref(), self.status, event.input, t);
            return None;
        }
        let mut fired = None;
        let mut open_picker = false;
        if let Some(SessionScreen::Home(home)) = screen {
            let s = a.session.as_mut()?;
            // Select only counts against the view the driver could see. Touch is
            // positional, so it only needs the screen to have been shown.
            let current_view = s.visible == Some(home) && s.visible_since.is_some_and(|v| t >= v);
            let shown = s.visible_since.is_some();
            let mut chosen = None;
            match event.input {
                Input::Next | Input::Previous if shown => {
                    s.focus = s.focus.step(event.input == Input::Next);
                    s.pressed = None;
                }
                Input::Select if current_view => chosen = Some(s.focus),
                Input::Down(x, y) if shown => s.pressed = SessionButton::at(x, y),
                Input::Move(x, y) => {
                    if s.pressed.is_some_and(|p| !p.bounds().contains(x, y)) {
                        s.pressed = None;
                    }
                }
                Input::Up(x, y) => {
                    if let Some(p) = s.pressed.take()
                        && p.bounds().contains(x, y)
                        && shown
                    {
                        chosen = Some(p);
                    }
                }
                _ => s.pressed = None,
            }
            match chosen {
                Some(SessionButton::Resume) => fired = Some(SessionAction::Resume),
                Some(SessionButton::BackToCar) => fired = Some(SessionAction::BackToCar),
                Some(page @ (SessionButton::Connections | SessionButton::Diagnostics | SessionButton::About)) => {
                    a.session_open_page(page);
                }
                None => {}
            }
        } else if let Some(SessionScreen::Page(desired)) = screen {
            let s = a.session.as_mut()?;
            let current_view = s.menu_visible == Some(desired) && s.menu_visible_since.is_some_and(|v| t >= v);
            let same_page = s.menu_visible.is_some_and(|v| v.page == desired.page);
            let current_page = same_page && s.menu_page_since.is_some_and(|v| t >= v);
            let allowed = current_view
                || matches!(event.input, Input::Cancel)
                || (current_page
                    && matches!(
                        event.input,
                        Input::Next | Input::Previous | Input::Down(..) | Input::Move(..) | Input::Up(..)
                    ));
            if !allowed {
                a.menu.apply(Event {
                    context,
                    input: Input::Cancel,
                });
                return None;
            }
            let (page, _) = a.menu.view();
            let mut forward = Some(event.input);
            let phones = page == super::menu::Page::Connections && self.phones.is_some();
            match event.input {
                Input::Select if phones && a.phone_focus => {
                    open_picker = true;
                    forward = None;
                }
                Input::Next | Input::Previous if phones => {
                    a.phone_focus = !a.phone_focus;
                    forward = None;
                }
                Input::Down(x, y) if phones && DETAIL[0].contains(x, y) => {
                    a.phone_pressed = true;
                    forward = Some(Input::Cancel);
                }
                Input::Move(x, y) if phones && a.phone_pressed => {
                    a.phone_pressed &= DETAIL[0].contains(x, y);
                    forward = Some(Input::Cancel);
                }
                Input::Up(x, y) if phones && a.phone_pressed => {
                    open_picker = DETAIL[0].contains(x, y);
                    a.phone_pressed = false;
                    forward = None;
                }
                // A knob without a back button: Select on the Back row goes back.
                Input::Select => forward = Some(Input::Back),
                Input::Down(..) => a.phone_pressed = false,
                _ => {}
            }
            if let Some(input) = forward {
                a.menu.apply(Event { context, input });
            }
            // Every way back out of a page lands on the session home.
            if a.menu.view().0 == super::menu::Page::Home {
                a.session_close_page();
            }
            if open_picker {
                a.set_picker(true);
            }
        }
        if fired.is_some() {
            self.deactivate();
        }
        fired
    }

    pub fn activate_pairing(&mut self, token: u64) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.pairing == Some(token))
        {
            return;
        }
        self.deactivate();
        self.activate();
        if let Some(a) = self.active.as_mut() {
            a.pairing = Some(token);
        }
    }

    /// Setup guidance after a car-side confirmation. Dismissal is the only
    /// input it accepts; it never touches a pairing or a bond.
    pub fn activate_setup(&mut self) {
        if self.active.as_ref().is_some_and(|a| a.setup) {
            return;
        }
        self.deactivate();
        self.activate();
        if let Some(a) = self.active.as_mut() {
            a.setup = true;
        }
    }

    pub fn setup_presented(&mut self, now: Instant) {
        if let Some(a) = self.active.as_mut()
            && a.setup
        {
            a.since.get_or_insert(now);
        }
    }

    /// True once, when the driver dismissed the guidance with a complete touch
    /// press and release on the button, or knob Select/Back. Needs a fresh,
    /// timestamped report after the screen was presented.
    pub fn setup_input(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) -> bool {
        if !self.active.as_ref().is_some_and(|a| a.setup) {
            return false;
        }
        // Reports from other devices leave the press alone; decode_input clears
        // it for a stale or untimed report from the bound device.
        let Some(event) = self.decode_input(uuid, report, timestamp, now) else {
            return false;
        };
        let Some(a) = self.active.as_mut() else {
            return false;
        };
        let done = match event.input {
            Input::Select | Input::Back => true,
            Input::Down(x, y) => {
                a.setup_pressed = SETUP_BACK.contains(x, y);
                false
            }
            Input::Move(x, y) => {
                a.setup_pressed &= SETUP_BACK.contains(x, y);
                false
            }
            Input::Up(x, y) => std::mem::take(&mut a.setup_pressed) && SETUP_BACK.contains(x, y),
            _ => {
                a.setup_pressed = false;
                false
            }
        };
        if done {
            self.deactivate();
        }
        done
    }

    pub fn activate_menu(&mut self) {
        if self.active.as_ref().is_some_and(|a| a.pairing.is_some() || a.setup) {
            self.deactivate();
        }
        self.activate();
    }

    pub fn pairing_presented(&mut self, token: u64, now: Instant) {
        if let Some(a) = self.active.as_mut()
            && a.pairing == Some(token)
        {
            a.since.get_or_insert(now);
        }
    }

    /// A pairing decision is single-use; a new request needs a new token and
    /// fresh neutral report. Only the explicit confirm region or select counts.
    pub fn pairing_input(&mut self, token: u64, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) -> Option<bool> {
        if self.active.as_ref()?.pairing != Some(token) {
            return None;
        }
        let event = self.decode_input(uuid, report, timestamp, now)?;
        let a = self.active.as_mut()?;
        let result = match event.input {
            Input::Select => Some(true),
            Input::Back => Some(false),
            Input::Down(x, y) => {
                a.confirm_pressed = PAIR_CONFIRM.contains(x, y);
                a.cancel_pressed = PAIR_CANCEL.contains(x, y);
                None
            }
            // Sliding off the pressed button abandons the press; it never decides.
            Input::Move(x, y) => {
                a.confirm_pressed &= PAIR_CONFIRM.contains(x, y);
                a.cancel_pressed &= PAIR_CANCEL.contains(x, y);
                None
            }
            Input::Up(x, y) if a.confirm_pressed && PAIR_CONFIRM.contains(x, y) => Some(true),
            Input::Up(x, y) if a.cancel_pressed && PAIR_CANCEL.contains(x, y) => Some(false),
            _ => {
                a.confirm_pressed = false;
                a.cancel_pressed = false;
                None
            }
        };
        if result.is_some() {
            self.deactivate();
        }
        result
    }

    pub fn deactivate(&mut self) {
        self.active = None;
    }
    pub fn set_status(&mut self, status: Status) {
        if self.status.kernel_pairing_window != status.kernel_pairing_window {
            if let Some(active) = self.active.as_mut() { active.pair_start_pressed = false; }
        }
        self.status = status;
    }
    pub fn view(&self) -> Option<View> {
        let active = self.active.as_ref()?;
        if active.pairing.is_some() || active.setup || active.session.is_some() {
            return None;
        }
        if active.picker.is_some() || active.designer.is_some() {
            return None;
        }
        let (page, focus) = active.menu.view();
        let status = Status {
            phones_available: self.phones.is_some(),
            layout_designer: self.layout_designer.then(|| {
                self.layout_error
                    .unwrap_or(Preset::of(self.layout.mode).name())
            }),
            ..self.status
        };
        let focus = if page == super::menu::Page::Connections && status.phones_available {
            usize::from(!active.phone_focus)
        } else if page == super::menu::Page::About && self.layout_designer {
            active.about_focus
        } else {
            focus
        };
        Some(View::new(page, focus, status))
    }

    /// Latest phone list from the phone authority. `None` closes the picker.
    pub fn set_phones(&mut self, phones: Option<Snapshot>) {
        if self.phones == phones {
            return;
        }
        self.phones = phones;
        let Some(a) = self.active.as_mut() else { return };
        match (self.phones.as_ref(), a.picker.as_mut()) {
            (None, Some(_)) => a.set_picker(false),
            (Some(snapshot), Some(picker)) => picker.sync(&Ctx {
                snapshot,
                phone: self.status.phone,
                idle: a.session.is_none(),
                pairing_window: self.status.kernel_pairing_window,
            }),
            _ => {}
        }
    }

    /// The picker screen to draw, if it is open.
    pub fn phones_view(&self) -> Option<PhonesView> {
        let a = self.active.as_ref()?;
        let snapshot = self.phones.as_ref()?;
        Some(a.picker.as_ref()?.view(&Ctx {
            snapshot,
            phone: self.status.phone,
            idle: a.session.is_none(),
            pairing_window: self.status.kernel_pairing_window,
        }))
    }

    pub fn phones_presented(&mut self, view: &PhonesView, now: Instant) {
        let (Some(a), Some(snapshot)) = (self.active.as_mut(), self.phones.as_ref()) else {
            return;
        };
        let ctx = Ctx {
            snapshot,
            phone: self.status.phone,
            idle: a.session.is_none(),
            pairing_window: self.status.kernel_pairing_window,
        };
        if let Some(p) = a.picker.as_mut() {
            a.since.get_or_insert(now);
            p.presented(view, &ctx, now);
        }
    }

    /// A chosen phone action. Single use.
    pub fn take_phone_action(&mut self) -> Option<PhoneAction> {
        self.active.as_mut()?.picker.as_mut()?.take_action()
    }
    pub fn presented(&mut self, view: View, now: Instant) {
        if self.view() != Some(view) {
            return;
        }
        if let Some(a) = self.active.as_mut() {
            a.since.get_or_insert(now);
            if a.visible.is_none_or(|old| old.page != view.page) {
                a.page_since = Some(now);
            }
            if a.visible != Some(view) {
                a.visible_since = Some(now);
            }
            a.visible = Some(view);
        }
    }
    fn decode_input(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) -> Option<Event> {
        let a = self.active.as_mut()?;
        if uuid != self.device.uuid {
            return None;
        }
        let since = a.since?;
        let valid = timestamp.filter(|t| {
            *t >= since && *t <= now && now.duration_since(*t) <= Duration::from_secs(2) && a.last.is_none_or(|last| *t > last)
        });
        let Some(t) = valid else {
            // A missing or stale report from this bound device can hide a release
            // or movement. Cancel capture; require neutral again.
            a.decoder.cancel();
            a.confirm_pressed = false;
            a.cancel_pressed = false;
            a.pair_start_pressed = false;
            a.preview_pressed = false;
            a.setup_pressed = false;
            a.designer_pressed = false;
            a.menu.apply(Event {
                context: a.context,
                input: Input::Cancel,
            });
            return None;
        };
        a.last = Some(t);
        a.decoder
            .decode(a.context, uuid, &self.device.display_uuid, report)
    }

    pub fn input(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) -> bool {
        if self.active.as_ref().is_some_and(|a| a.picker.is_some()) {
            let Some(event) = self.decode_input(uuid, report, timestamp, now) else {
                return false;
            };
            let (Some(a), Some(t)) = (self.active.as_mut(), timestamp) else {
                return false;
            };
            return a.route_picker(self.phones.as_ref(), self.status, event.input, t) == Outcome::OpenPairing;
        }
        if self.active.as_ref().is_some_and(|a| a.designer.is_some()) {
            self.designer_input(uuid, report, timestamp, now);
            return false;
        }
        let desired = self.view();
        if desired.is_none() {
            return false;
        }
        let Some(event) = self.decode_input(uuid, report, timestamp, now) else {
            return false;
        };
        let Some(a) = self.active.as_mut() else {
            return false;
        };
        // Do not select an unseen page/focus. Rotary motion can coalesce on the
        // home page; touch and select are gated by the last delivered view.
        let same_page = a
            .visible
            .zip(desired)
            .is_some_and(|(visible, desired)| visible.page == desired.page);
        let t = timestamp.expect("decoded timestamp");
        let current_view = a.visible == desired && a.visible_since.is_some_and(|since| t >= since);
        let current_page = same_page && a.page_since.is_some_and(|since| t >= since);
        let allowed = current_view
            || matches!(event.input, Input::Cancel)
            || (current_page
                && matches!(
                    event.input,
                    Input::Next | Input::Previous | Input::Down(..) | Input::Move(..) | Input::Up(..)
                ));
        if allowed {
            let connections = desired.is_some_and(|v| v.page == super::menu::Page::Connections);
            let phones = connections && self.phones.is_some();
            let pair_action = connections && self.status.kernel_pairing_window == Some(false);
            let bounds = DETAIL[3];
            let preview_action = desired.is_some_and(|v| v.page == super::menu::Page::About) && self.status.preview_available;
            let mut open = false;
            let mut open_picker = false;
            let mut open_designer = false;
            let mut event = event;
            if self.layout_designer && desired.is_some_and(|v| v.page == super::menu::Page::About) {
                let row = DETAIL[2];
                let preview = self.status.preview_available;
                let items = 2 + usize::from(preview);
                match event.input {
                    Input::Next | Input::Previous => {
                        let step = if event.input == Input::Next { 1 } else { items - 1 };
                        a.about_focus = (a.about_focus.min(items - 1) + step) % items;
                        event.input = Input::Cancel;
                    }
                    Input::Select if current_view => {
                        event.input = match a.about_focus.min(items - 1) {
                            0 => {
                                open_designer = true;
                                Input::Cancel
                            }
                            1 if preview => {
                                a.preview_requested = true;
                                Input::Cancel
                            }
                            _ => Input::Back,
                        };
                    }
                    Input::Down(x, y) => a.designer_pressed = row.contains(x, y),
                    Input::Move(x, y) => a.designer_pressed &= row.contains(x, y),
                    Input::Up(x, y) => {
                        open_designer = std::mem::take(&mut a.designer_pressed) && current_view && row.contains(x, y);
                    }
                    _ => a.designer_pressed = false,
                }
            } else {
                a.designer_pressed = false;
            }
            if phones {
                let phone_row = DETAIL[0];
                match event.input {
                    Input::Next | Input::Previous => {
                        a.phone_focus = !a.phone_focus;
                        event.input = Input::Cancel;
                    }
                    Input::Select if current_view => {
                        if a.phone_focus {
                            open_picker = true;
                            event.input = Input::Cancel;
                        } else {
                            event.input = Input::Back;
                        }
                    }
                    Input::Down(x, y) if current_page => {
                        a.phone_pressed = phone_row.contains(x, y);
                    }
                    Input::Move(x, y) => a.phone_pressed &= phone_row.contains(x, y),
                    Input::Up(x, y) => {
                        open_picker = current_page && a.phone_pressed && phone_row.contains(x, y);
                        a.phone_pressed = false;
                        if open_picker {
                            event.input = Input::Cancel;
                        }
                    }
                    _ => a.phone_pressed = false,
                }
            }
            if pair_action && current_view && !(phones && matches!(event.input, Input::Select)) {
                match event.input {
                    Input::Select => { open = true; a.pair_start_pressed = false; }
                    Input::Down(x, y) => a.pair_start_pressed = bounds.contains(x, y),
                    Input::Move(x, y) => a.pair_start_pressed &= bounds.contains(x, y),
                    Input::Up(x, y) => {
                        open = a.pair_start_pressed && bounds.contains(x, y);
                        a.pair_start_pressed = false;
                    }
                    _ => a.pair_start_pressed = false,
                }
            } else {
                a.pair_start_pressed = false;
            }
            if preview_action && current_view {
                match event.input {
                    Input::Select => a.preview_requested = true,
                    Input::Down(x, y) => a.preview_pressed = bounds.contains(x, y),
                    Input::Move(x, y) => a.preview_pressed &= bounds.contains(x, y),
                    Input::Up(x, y) => a.preview_requested = std::mem::take(&mut a.preview_pressed) && bounds.contains(x, y),
                    _ => a.preview_pressed = false,
                }
            } else {
                a.preview_pressed = false;
            }
            a.menu.apply(event);
            if a.preview_requested {
                // Force fresh neutral input before a subsequent action.
                a.decoder.cancel();
            }
            if open_picker {
                a.set_picker(true);
                return false;
            }
            if open_designer {
                a.designer = Some(Designer::new(self.layout, self.width, self.height));
                a.forget_seen();
                return false;
            }
            if open {
                // Force fresh neutral input before a subsequent action.
                a.decoder.cancel();
                return true;
            }
        } else {
            a.pair_start_pressed = false;
            a.preview_pressed = false;
            a.designer_pressed = false;
            a.menu.apply(Event {
                context: a.context,
                input: Input::Cancel,
            });
        }
        false
    }

    fn designer_input(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) {
        let Some(event) = self.decode_input(uuid, report, timestamp, now) else {
            return;
        };
        let (Some(a), Some(t)) = (self.active.as_mut(), timestamp) else {
            return;
        };
        let Some(outcome) = a.designer.as_mut().and_then(|d| d.input(event.input, t)) else {
            return;
        };
        if let DesignerOutcome::Applied(config) = outcome {
            self.layout = config;
            self.applied_layout = Some(config);
            let display = (self.width, self.height);
            let saved = self
                .layout_config
                .as_deref()
                .map(|path| layout_config::save(path, config, display));
            self.layout_error = saved.and_then(Result::err).map(|err| {
                warn!("Layout not saved: {err}");
                err.status()
            });
        }
        // Back to the About page, which has to be seen again before it acts.
        a.designer = None;
        a.forget_seen();
    }

    /// A preview the driver asked for on the About page. Single use.
    pub fn take_preview(&mut self) -> bool {
        self.active
            .as_mut()
            .is_some_and(|a| std::mem::take(&mut a.preview_requested))
    }

    /// One report received while a preview plays. Returns false only for a
    /// release/idle report of the bound device. Anything else is user input: the
    /// clip must stop, and the report must not act on the hidden page.
    pub fn preview_interrupted(&mut self, uuid: &str, report: &[u8]) -> bool {
        let Some(a) = self.active.as_mut() else { return true };
        let idle = uuid == self.device.uuid
            && if a.decoder.is_touch() {
                report.len() == 5 && report[0] == 0
            } else {
                !report.is_empty() && report.iter().all(|b| *b == 0)
            };
        if idle {
            // Arms the decoder; an idle report never yields an action.
            a.decoder
                .decode(a.context, uuid, &self.device.display_uuid, report);
            return false;
        }
        a.decoder.cancel();
        a.menu.apply(Event {
            context: a.context,
            input: Input::Cancel,
        });
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::native_dashboard::menu::Page;
    fn fixture() -> (Display, HidDevice) {
        (
            Display {
                uuid: "main".into(),
                width_pixels: 800,
                height_pixels: 480,
                ..Default::default()
            },
            HidDevice {
                uuid: "knob".into(),
                display_uuid: "main".into(),
                hid_descriptor: catplay_hid::KnobMinimalReport::descriptor().into(),
                ..Default::default()
            },
        )
    }
    fn hid(uuid: &str, descriptor: &[u8]) -> HidDevice {
        HidDevice {
            uuid: uuid.into(),
            display_uuid: "main".into(),
            hid_descriptor: descriptor.to_vec().into(),
            ..Default::default()
        }
    }
    fn touch(uuid: &str) -> HidDevice {
        hid(uuid, &catplay_hid::TouchScreenSingleReport::descriptor(799, 479))
    }
    fn knob(uuid: &str) -> HidDevice {
        hid(uuid, &catplay_hid::KnobMinimalReport::descriptor())
    }
    fn unsupported(uuid: &str) -> HidDevice {
        hid(uuid, &[0x05, 0x0C, 0x09, 0x01])
    }
    fn selected(display: &Display, devices: &[HidDevice]) -> String {
        Controller::negotiate(display, devices).unwrap().device.uuid
    }
    fn rejected(display: &Display, devices: &[HidDevice]) -> Rejection {
        Controller::negotiate(display, devices).err().unwrap()
    }
    fn counts(total: usize, touch: usize, knob: usize) -> HidCounts {
        HidCounts {
            total,
            on_display: touch + knob,
            unique_uuid: touch + knob,
            touch,
            knob,
        }
    }

    #[test]
    fn single_supported_hid_is_selected_whatever_the_display_declares() {
        let (mut display, _) = fixture();
        assert_eq!(selected(&display, &[touch("t")]), "t");
        display.primary_input_device = Some(PrimaryInputDevice::Knob);
        assert_eq!(selected(&display, &[touch("t")]), "t");
    }

    #[test]
    fn one_supported_hid_among_three_is_selected() {
        let (display, _) = fixture();
        let mut elsewhere = touch("elsewhere");
        elsewhere.display_uuid = "other".into();
        assert_eq!(selected(&display, &[unsupported("media"), elsewhere, touch("t")]), "t");
    }

    #[test]
    fn declared_input_kind_breaks_a_tie_in_any_order() {
        let (mut display, _) = fixture();
        display.features = DisplayFeature::HIGHFI_TOUCH;
        for devices in [
            [knob("k"), touch("t"), unsupported("media")],
            [unsupported("media"), touch("t"), knob("k")],
        ] {
            for primary in [None, Some(PrimaryInputDevice::Unknown)] {
                display.primary_input_device = primary;
                assert_eq!(selected(&display, &devices), "t");
            }
        }
        // An explicit primary input outranks the feature flags.
        display.primary_input_device = Some(PrimaryInputDevice::Knob);
        assert_eq!(selected(&display, &[touch("t"), knob("k")]), "k");
        display.features = DisplayFeature::HIGHFI_TOUCH | DisplayFeature::KNOBS;
        display.primary_input_device = Some(PrimaryInputDevice::TouchScreen);
        assert_eq!(selected(&display, &[knob("k"), touch("t")]), "t");
    }

    #[test]
    fn multiple_matching_touch_devices_stay_ambiguous() {
        let (mut display, _) = fixture();
        display.features = DisplayFeature::HIGHFI_TOUCH;
        display.primary_input_device = Some(PrimaryInputDevice::TouchScreen);
        assert_eq!(
            rejected(&display, &[touch("a"), touch("b"), knob("k")]),
            Rejection::AmbiguousHid {
                counts: counts(3, 2, 1),
                preferred: Some(InputKind::Touch)
            }
        );
    }

    #[test]
    fn tie_without_a_single_declared_kind_stays_ambiguous() {
        let (mut display, _) = fixture();
        let devices = [touch("t"), knob("k")];
        let ambiguous = Rejection::AmbiguousHid {
            counts: counts(2, 1, 1),
            preferred: None,
        };
        for features in [DisplayFeature::empty(), DisplayFeature::HIGHFI_TOUCH | DisplayFeature::KNOBS] {
            display.features = features;
            assert_eq!(rejected(&display, &devices), ambiguous);
        }
        display.features = DisplayFeature::HIGHFI_TOUCH;
        display.primary_input_device = Some(PrimaryInputDevice::Touchpad);
        assert_eq!(rejected(&display, &devices), ambiguous);
    }

    #[test]
    fn zero_matching_hid_devices_are_rejected_with_counts() {
        let (display, _) = fixture();
        assert_eq!(rejected(&display, &[]), Rejection::NoSupportedHid(counts(0, 0, 0)));
        let mut elsewhere = touch("elsewhere");
        elsewhere.display_uuid = "other".into();
        assert_eq!(
            rejected(&display, &[elsewhere, unsupported("media"), touch("dup"), touch("dup")]),
            Rejection::NoSupportedHid(HidCounts {
                total: 4,
                on_display: 3,
                unique_uuid: 1,
                touch: 0,
                knob: 0,
            })
        );
    }

    #[test]
    fn display_rejection_is_reported_separately_from_hid() {
        let (mut display, device) = fixture();
        display.initial_view_area = Some(0);
        assert_eq!(rejected(&display, &[device]), Rejection::Display("view areas declared"));
    }

    #[test]
    fn kernel_pairing_action_requires_visible_enabled_connections_page() {
        let (display, device) = fixture();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let step = |n| t + Duration::from_millis(n);
        c.activate();
        c.presented(c.view().unwrap(), step(1));
        assert!(!c.input("knob", &[0, 0], Some(step(2)), step(2)));
        assert!(!c.input("knob", &[1, 0], Some(step(3)), step(3)));
        assert_eq!(c.view().unwrap().page, Page::Connections);
        c.presented(c.view().unwrap(), step(4));
        assert!(!c.input("knob", &[0, 0], Some(step(5)), step(5)));
        assert!(!c.input("knob", &[1, 0], Some(step(6)), step(6)));
        c.set_status(Status { kernel_pairing_window: Some(false), ..Status::default() });
        assert!(!c.input("knob", &[0, 0], Some(step(7)), step(7)));
        assert!(!c.input("knob", &[1, 0], Some(step(8)), step(8))); // unseen action
        c.presented(c.view().unwrap(), step(9));
        assert!(!c.input("knob", &[0, 0], Some(step(10)), step(10)));
        assert!(!c.input("wrong", &[1, 0], Some(step(11)), step(11)));
        assert!(c.input("knob", &[1, 0], Some(step(12)), step(12)));
        c.set_status(Status { kernel_pairing_window: Some(true), ..Status::default() });
        c.presented(c.view().unwrap(), step(13));
        assert!(!c.input("knob", &[0, 0], Some(step(14)), step(14)));
        assert!(!c.input("knob", &[1, 0], Some(step(15)), step(15)));
        c.deactivate();
        assert!(!c.input("knob", &[1, 0], Some(step(16)), step(16)));
    }
    #[test]
    fn negotiated_display_and_device_are_unambiguous() {
        let (mut display, device) = fixture();
        assert!(Controller::negotiate(&display, &[device.clone()]).is_ok());
        assert!(Controller::negotiate(&display, &[device.clone(), device.clone()]).is_err());
        let mut second = device.clone();
        second.uuid = "second".into();
        assert!(Controller::negotiate(&display, &[device.clone(), second]).is_err());
        display.stream_type = Some(StreamType::AltScreen);
        assert!(Controller::negotiate(&display, &[device]).is_err());
    }
    #[test]
    fn fake_peer_handoff_and_visible_frame_gate() {
        let (display, device) = fixture();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let step = |n| t + Duration::from_millis(n);
        c.activate();
        c.input("knob", &[0, 0], Some(step(1)), step(1));
        c.presented(c.view().unwrap(), step(2));
        c.input("knob", &[1, 0], Some(step(3)), step(3));
        assert_eq!(c.view().unwrap().page, Page::Home);
        c.input("knob", &[0, 0], Some(step(4)), step(4));
        c.input("knob", &[0, 1], Some(step(5)), step(5));
        c.input("knob", &[1, 0], Some(step(6)), step(6)); // unseen focus
        assert_eq!(c.view().unwrap().page, Page::Home);
        c.presented(c.view().unwrap(), step(7));
        c.input("knob", &[0, 0], Some(step(8)), step(8));
        c.input("knob", &[1, 0], Some(step(9)), step(9));
        assert_eq!(c.view().unwrap().page, Page::Diagnostics);
        c.deactivate();
        assert!(c.view().is_none());
        c.activate();
        c.presented(c.view().unwrap(), step(10));
        c.input("knob", &[0, 0], Some(step(8)), step(11));
        c.input("knob", &[1, 0], Some(step(11)), step(11));
        assert_eq!(c.view().unwrap().page, Page::Home);
    }
    #[test]
    fn touch_release_can_precede_focus_redraw() {
        let (display, mut device) = fixture();
        device.hid_descriptor = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        c.activate();
        c.presented(c.view().unwrap(), t);
        for (i, down) in [false, true, false].into_iter().enumerate() {
            let when = t + Duration::from_millis(i as u64 + 1);
            let report = catplay_hid::TouchScreenSingleReport::new(down, 100, 230).to_bytes();
            c.input("knob", &report, Some(when), when);
        }
        assert_eq!(c.view().unwrap().page, Page::Diagnostics);
    }
    #[test]
    fn pairing_requires_fresh_render_and_neutral_and_exact_token() {
        let (display, device) = fixture();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let when = |n| t + Duration::from_millis(n);
        c.activate_pairing(1);
        assert_eq!(c.pairing_input(1, "knob", &[0, 0], Some(when(1)), when(1)), None);
        c.pairing_presented(1, when(2));
        assert_eq!(c.pairing_input(1, "knob", &[1, 0], Some(when(3)), when(3)), None);
        c.pairing_input(1, "knob", &[0, 0], Some(when(4)), when(4));
        c.activate_pairing(2);
        c.pairing_presented(1, when(5));
        assert_eq!(c.pairing_input(2, "knob", &[1, 0], Some(when(6)), when(6)), None);
        c.pairing_presented(2, when(7));
        assert_eq!(c.pairing_input(1, "knob", &[0, 0], Some(when(8)), when(8)), None);
        c.pairing_input(2, "knob", &[0, 0], Some(when(9)), when(9));
        assert_eq!(c.pairing_input(2, "knob", &[0, 1], Some(when(10)), when(10)), None);
        assert_eq!(c.pairing_input(2, "knob", &[1, 0], Some(when(11)), when(11)), Some(true));
        assert_eq!(c.pairing_input(2, "knob", &[1, 0], Some(when(12)), when(12)), None);
    }

    #[test]
    fn setup_back_needs_fresh_render_and_a_complete_touch_release() {
        let (display, mut device) = fixture();
        device.hid_descriptor = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let n = std::cell::Cell::new(0u64);
        let send = |c: &mut Controller, down: bool, x: u16, y: u16| {
            n.set(n.get() + 1);
            let when = t + Duration::from_millis(n.get());
            let report = catplay_hid::TouchScreenSingleReport::new(down, x, y).to_bytes();
            c.setup_input("knob", &report, Some(when), when)
        };
        c.activate_setup();
        // Not yet presented: nothing counts.
        assert!(!send(&mut c, false, 400, 440));
        assert!(!send(&mut c, true, 400, 440));
        assert!(!send(&mut c, false, 400, 440));
        c.setup_presented(t + Duration::from_millis(10));
        n.set(10);
        // A release without a press on the button (touch began elsewhere) never dismisses.
        assert!(!send(&mut c, false, 400, 440));
        assert!(!send(&mut c, true, 400, 50));
        assert!(!send(&mut c, true, 400, 440));
        assert!(!send(&mut c, false, 400, 440));
        // Press inside, slide off, release: no dismissal.
        assert!(!send(&mut c, true, 400, 440));
        assert!(!send(&mut c, true, 400, 50));
        assert!(!send(&mut c, false, 400, 440));
        // Complete press and release on the button dismisses once.
        assert!(!send(&mut c, true, 400, 440));
        assert!(send(&mut c, false, 400, 440));
        assert!(!send(&mut c, false, 400, 440));
    }

    #[test]
    fn setup_press_survives_other_devices_but_not_stale_reports() {
        let (display, mut device) = fixture();
        device.hid_descriptor = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let when = |n| t + Duration::from_millis(n);
        let touch = |down, x, y| catplay_hid::TouchScreenSingleReport::new(down, x, y).to_bytes();
        c.activate_setup();
        c.setup_presented(t);
        assert!(!c.setup_input("knob", &touch(false, 400, 440), Some(when(1)), when(1)));
        assert!(!c.setup_input("knob", &touch(true, 400, 440), Some(when(2)), when(2)));
        // Another device's report does not cancel the driver's press.
        assert!(!c.setup_input("other", &touch(false, 0, 0), Some(when(3)), when(3)));
        assert!(c.setup_input("knob", &touch(false, 400, 440), Some(when(4)), when(4)));

        // A stale report from the bound device abandons the press.
        c.activate_setup();
        c.setup_presented(when(10));
        assert!(!c.setup_input("knob", &touch(false, 400, 440), Some(when(11)), when(11)));
        assert!(!c.setup_input("knob", &touch(true, 400, 440), Some(when(12)), when(12)));
        assert!(!c.setup_input("knob", &touch(true, 400, 440), None, when(13)));
        assert!(!c.setup_input("knob", &touch(false, 400, 440), Some(when(14)), when(14)));
    }

    #[test]
    fn setup_back_knob_select_or_back_and_wrong_device() {
        let (display, device) = fixture();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let when = |n| t + Duration::from_millis(n);
        c.activate_setup();
        c.setup_presented(t);
        assert!(!c.setup_input("knob", &[0, 0], Some(when(1)), when(1)));
        assert!(!c.setup_input("other", &[1, 0], Some(when(2)), when(2)));
        // A missing timestamp is rejected as stale input.
        assert!(!c.setup_input("knob", &[1, 0], None, when(3)));
        assert!(!c.setup_input("knob", &[0, 0], Some(when(4)), when(4)));
        assert!(c.setup_input("knob", &[1, 0], Some(when(5)), when(5)));
        assert!(!c.setup_input("knob", &[1, 0], Some(when(6)), when(6)));
        // The setup screen is never the dashboard menu.
        c.activate_setup();
        assert!(c.view().is_none());
        c.activate_menu();
        assert!(c.view().is_some());
    }

    #[test]
    fn pairing_touch_requires_complete_confirm_gesture() {
        let (display, mut device) = fixture();
        device.hid_descriptor = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        c.activate_pairing(1);
        c.pairing_presented(1, t);
        for (i, (down, y)) in [(false, 350), (true, 350), (true, 100), (false, 350), (true, 350), (false, 350)]
            .into_iter()
            .enumerate()
        {
            let when = t + Duration::from_millis(i as u64 + 1);
            let report = catplay_hid::TouchScreenSingleReport::new(down, 650, y).to_bytes();
            assert_eq!(
                c.pairing_input(1, "knob", &report, Some(when), when),
                if i == 5 { Some(true) } else { None }
            );
        }
    }
    #[test]
    fn pairing_touch_cancel_and_slide_off_decisions() {
        let (display, mut device) = fixture();
        device.hid_descriptor = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let n = std::cell::Cell::new(0u64);
        let send = |c: &mut Controller, down: bool, x: u16, y: u16| {
            n.set(n.get() + 1);
            let when = t + Duration::from_millis(n.get());
            let report = catplay_hid::TouchScreenSingleReport::new(down, x, y).to_bytes();
            c.pairing_input(1, "knob", &report, Some(when), when)
        };
        c.activate_pairing(1);
        c.pairing_presented(1, t);
        // Cancel (left, y 350 is in the button row) needs press and release inside.
        assert_eq!(send(&mut c, false, 150, 350), None);
        assert_eq!(send(&mut c, true, 150, 350), None);
        assert_eq!(send(&mut c, false, 150, 350), Some(false));
        // Another release for the same token after the decision does nothing.
        assert_eq!(send(&mut c, false, 150, 350), None);
        // A wrong device uuid is ignored even inside the Pair button.
        let when = t + Duration::from_millis(50);
        let pair_down = catplay_hid::TouchScreenSingleReport::new(true, 650, 350).to_bytes();
        assert_eq!(c.pairing_input(1, "other", &pair_down, Some(when), when), None);
        c.activate_pairing(1);
        c.pairing_presented(1, t + Duration::from_millis(100));
        // Slide Cancel -> Pair and release: no decision. Slide Pair -> Cancel likewise.
        n.set(100);
        assert_eq!(send(&mut c, false, 150, 350), None);
        assert_eq!(send(&mut c, true, 150, 350), None);
        assert_eq!(send(&mut c, true, 650, 350), None);
        assert_eq!(send(&mut c, false, 650, 350), None);
        assert_eq!(send(&mut c, true, 650, 350), None);
        assert_eq!(send(&mut c, true, 150, 350), None);
        assert_eq!(send(&mut c, false, 150, 350), None);
        // Press outside both buttons and release on Cancel: no decision.
        assert_eq!(send(&mut c, true, 150, 100), None);
        assert_eq!(send(&mut c, true, 150, 350), None);
        assert_eq!(send(&mut c, false, 150, 350), None);
        // A stale token never decides.
        let when = t + Duration::from_millis(500);
        let report = catplay_hid::TouchScreenSingleReport::new(true, 150, 350).to_bytes();
        assert_eq!(c.pairing_input(9, "knob", &report, Some(when), when), None);
    }
    #[test]
    fn delayed_select_cannot_activate_newly_submitted_focus() {
        let (display, device) = fixture();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let when = |n| t + Duration::from_millis(n);
        c.activate();
        c.presented(c.view().unwrap(), t);
        c.input("knob", &[0, 0], Some(t), t);
        c.input("knob", &[0, 1], Some(when(1)), when(1));
        c.presented(c.view().unwrap(), when(10));
        c.input("knob", &[1, 0], Some(when(2)), when(11));
        assert_eq!(c.view().unwrap().page, Page::Home);
        c.input("knob", &[0, 0], Some(when(12)), when(12));
        c.input("knob", &[1, 0], Some(when(13)), when(13));
        assert_eq!(c.view().unwrap().page, Page::Diagnostics);
    }

    #[test]
    fn missing_timestamp_during_pairing_touch_cancels_capture() {
        let (display, mut device) = fixture();
        device.hid_descriptor = catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        let when = |n| t + Duration::from_millis(n);
        c.activate_pairing(1);
        c.pairing_presented(1, t);
        let r = |down, y| catplay_hid::TouchScreenSingleReport::new(down, 650, y).to_bytes();
        c.pairing_input(1, "knob", &r(false, 350), Some(t), t);
        c.pairing_input(1, "knob", &r(true, 350), Some(when(1)), when(1));
        c.pairing_input(1, "knob", &r(true, 100), None, when(2));
        assert_eq!(c.pairing_input(1, "knob", &r(false, 350), Some(when(3)), when(3)), None);
        c.pairing_input(1, "knob", &r(true, 350), Some(when(4)), when(4));
        assert_eq!(c.pairing_input(1, "knob", &r(false, 350), Some(when(5)), when(5)), Some(true));
    }
    #[test]
    fn wrong_source_missing_and_replayed_timestamp_are_rejected() {
        let (display, device) = fixture();
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        let t = Instant::now();
        c.activate();
        c.presented(c.view().unwrap(), t);
        c.input("other", &[0, 0], Some(t), t);
        c.input("knob", &[0, 0], None, t);
        c.input("knob", &[1, 0], Some(t), t);
        c.input("knob", &[0, 0], Some(t), t);
        let next = t + Duration::from_millis(1);
        c.input("knob", &[1, 0], Some(next), next);
        assert_eq!(c.view().unwrap().page, Page::Home);
    }
}

#[cfg(test)]
mod native_dashboard_status_tests {
    use super::super::presentation::Availability;
    use super::*;
    #[test]
    fn status_updates_are_visible_only_on_relevant_pages() {
        let display = Display {
            uuid: "main".into(),
            width_pixels: 800,
            height_pixels: 480,
            ..Default::default()
        };
        let device = HidDevice {
            uuid: "knob".into(),
            display_uuid: "main".into(),
            hid_descriptor: catplay_hid::KnobMinimalReport::descriptor().into(),
            ..Default::default()
        };
        let mut c = Controller::negotiate(&display, &[device]).unwrap();
        c.activate();
        let before = c.view().unwrap();
        let status = Status {
            phone: PhoneState::Disconnected,
            bluetooth: Availability::Ready,
            projection: Availability::Inactive,
            ..Status::default()
        };
        c.set_status(status);
        assert_eq!(c.view(), Some(before));
        let t = Instant::now();
        c.presented(before, t);
        c.input("knob", &[0, 0], Some(t), t);
        let next = t + Duration::from_millis(1);
        c.input("knob", &[1, 0], Some(next), next);
        let v = c.view().unwrap();
        assert_eq!(v.lines[2].unwrap().label, "Pairing agent");
        assert_eq!(v.lines[2].unwrap().value, "Ready");
        assert_eq!(v.lines[4].unwrap().value, "Inactive");
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::ui::native_dashboard::menu::Page;

    fn display() -> Display {
        Display {
            uuid: "main".into(),
            width_pixels: 800,
            height_pixels: 480,
            ..Default::default()
        }
    }
    fn device(descriptor: Vec<u8>) -> HidDevice {
        HidDevice {
            uuid: "dev".into(),
            display_uuid: "main".into(),
            hid_descriptor: descriptor.into(),
            ..Default::default()
        }
    }
    struct Rig {
        c: Controller,
        t: Instant,
    }
    impl Rig {
        fn new(descriptor: Vec<u8>) -> Self {
            let mut c = Controller::negotiate(&display(), &[device(descriptor)]).unwrap();
            c.set_status(Status {
                kernel_pairing_window: Some(false),
                ..Status::default()
            });
            c.activate_session();
            Self { c, t: Instant::now() }
        }
        fn knob() -> Self {
            Self::new(catplay_hid::KnobMinimalReport::descriptor().into())
        }
        fn touch() -> Self {
            Self::new(catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into())
        }
        /// The renderer delivered the current screen; later input is valid.
        fn present(&mut self) {
            self.t += Duration::from_millis(5);
            let screen = self.c.session_screen().unwrap();
            self.c.session_presented(screen, self.t);
            self.t += Duration::from_millis(5);
        }
        fn send(&mut self, report: &[u8]) -> Option<SessionAction> {
            self.t += Duration::from_millis(1);
            self.c.session_input("dev", report, Some(self.t), self.t)
        }
        /// Press one knob report and release it.
        fn knob_press(&mut self, report: &[u8]) -> Option<SessionAction> {
            self.send(&[0, 0]);
            let action = self.send(report);
            self.send(&[0, 0]);
            action
        }
        fn home_focus(&self) -> SessionButton {
            match self.c.session_screen() {
                Some(SessionScreen::Home(v)) => v.focus,
                other => panic!("expected session home, got {other:?}"),
            }
        }
        fn page(&self) -> View {
            match self.c.session_screen() {
                Some(SessionScreen::Page(v)) => v,
                other => panic!("expected session page, got {other:?}"),
            }
        }
    }
    const SELECT: [u8; 2] = [1, 0];
    const NEXT: [u8; 2] = [0, 1];
    const PREV: [u8; 2] = [0, 255];

    #[test]
    fn input_before_the_screen_is_presented_is_ignored() {
        let mut r = Rig::knob();
        assert_eq!(r.knob_press(&SELECT), None);
        assert!(r.c.session_engaged());
        r.present();
        assert_eq!(r.knob_press(&SELECT), Some(SessionAction::Resume));
        assert!(!r.c.session_engaged());
    }

    const PAGE_BUTTONS: [(SessionButton, Page, Rect); 3] = [
        (SessionButton::Connections, Page::Connections, SESSION_CONNECTIONS),
        (SessionButton::Diagnostics, Page::Diagnostics, SESSION_DIAGNOSTICS),
        (SessionButton::About, Page::About, SESSION_ABOUT),
    ];

    #[test]
    fn knob_cycles_five_buttons_with_wrap_and_actions_fire_once() {
        let mut r = Rig::knob();
        r.present();
        assert_eq!(r.home_focus(), SessionButton::Resume);
        for expected in [
            SessionButton::BackToCar,
            SessionButton::Connections,
            SessionButton::Diagnostics,
            SessionButton::About,
            SessionButton::Resume,
        ] {
            assert_eq!(r.knob_press(&NEXT), None);
            assert_eq!(r.home_focus(), expected);
        }
        assert_eq!(r.knob_press(&PREV), None);
        assert_eq!(r.home_focus(), SessionButton::About);
        r.knob_press(&NEXT);
        r.knob_press(&NEXT);
        assert_eq!(r.home_focus(), SessionButton::BackToCar);
        r.present();
        assert_eq!(r.knob_press(&SELECT), Some(SessionAction::BackToCar));
        assert_eq!(r.knob_press(&SELECT), None, "single use");
        assert_eq!(r.c.session_screen(), None);
    }

    #[test]
    fn pages_are_local_pairing_is_never_offered_and_knob_returns_to_their_row() {
        for (button, page, _) in PAGE_BUTTONS {
            let mut r = Rig::knob();
            r.present();
            while r.home_focus() != button {
                r.knob_press(&NEXT);
            }
            r.present();
            assert_eq!(r.knob_press(&SELECT), None, "a page never ends the session");
            assert!(r.c.session_engaged());
            assert_eq!(r.page().page, page);
            // Input that raced the new screen is not acted on.
            assert_eq!(r.knob_press(&SELECT), None);
            assert_eq!(r.page().page, page);
            r.present();
            for line in r.page().lines.iter().flatten() {
                assert!(
                    line.label != "Pair new phone" && line.label != "Pairing open",
                    "pairing offered in a session: {}",
                    line.label
                );
            }
            // Select on a sub-page goes back, because the knob has no back button.
            assert_eq!(r.knob_press(&SELECT), None);
            assert!(r.c.session_engaged());
            assert_eq!(r.home_focus(), button);
            r.present();
            assert_eq!(r.knob_press(&SELECT), None);
            assert_eq!(r.page().page, page, "reopens after return");
        }
    }

    fn at(b: Rect) -> (u16, u16) {
        let px = |n: u16, span: u32| (u32::from(n) * span / 1000) as u16;
        (px(b.x + b.w / 2, 799), px(b.y + b.h / 2, 479))
    }

    fn tap(r: &mut Rig, b: Rect) -> Option<SessionAction> {
        let (x, y) = at(b);
        r.send(&catplay_hid::TouchScreenSingleReport::new(false, 0, 0).to_bytes());
        let down = r.send(&catplay_hid::TouchScreenSingleReport::new(true, x, y).to_bytes());
        assert_eq!(down, None, "acts on release, not press");
        r.send(&catplay_hid::TouchScreenSingleReport::new(false, x, y).to_bytes())
    }

    #[test]
    fn touch_opens_each_page_and_back_returns_to_the_single_home() {
        use crate::ui::native_dashboard::layout::BACK;
        let mut r = Rig::touch();
        for (button, page, bounds) in PAGE_BUTTONS {
            r.present();
            assert_eq!(tap(&mut r, bounds), None);
            assert_eq!(r.page().page, page);
            // A tap that raced the new screen is ignored.
            assert_eq!(tap(&mut r, BACK), None);
            assert_eq!(r.page().page, page);
            r.present();
            assert_eq!(tap(&mut r, BACK), None);
            assert_eq!(r.home_focus(), button);
        }
        r.present();
        assert_eq!(tap(&mut r, SESSION_RESUME), Some(SessionAction::Resume));
        assert_eq!(r.c.session_screen(), None);
    }

    #[test]
    fn touch_back_to_car_and_a_slide_off_cancels() {
        let mut r = Rig::touch();
        r.present();
        let (x, y) = at(SESSION_BACK_TO_CAR);
        let (ox, oy) = at(SESSION_RESUME);
        r.send(&catplay_hid::TouchScreenSingleReport::new(false, 0, 0).to_bytes());
        r.send(&catplay_hid::TouchScreenSingleReport::new(true, x, y).to_bytes());
        r.send(&catplay_hid::TouchScreenSingleReport::new(true, ox, oy).to_bytes());
        let up = r.send(&catplay_hid::TouchScreenSingleReport::new(false, ox, oy).to_bytes());
        assert_eq!(up, None, "down on one button, up on another does nothing");
        assert!(r.c.session_engaged());
        assert_eq!(tap(&mut r, SESSION_BACK_TO_CAR), Some(SessionAction::BackToCar));
    }

    #[test]
    fn leaving_the_session_clears_everything() {
        let mut r = Rig::knob();
        r.present();
        r.knob_press(&NEXT);
        r.knob_press(&NEXT);
        r.present();
        r.knob_press(&SELECT);
        assert_eq!(r.page().page, Page::Connections);
        r.c.deactivate();
        assert!(!r.c.session_engaged());
        assert_eq!(r.c.session_screen(), None);
        assert_eq!(r.c.session_input("dev", &SELECT, Some(r.t), r.t), None);
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use crate::phone_picker::{ActionKind, PhoneId, sample_list, sample_mac};
    use crate::ui::native_dashboard::menu::Page;

    fn snapshot(generation: u64, phones: u8) -> Snapshot {
        Snapshot {
            generation,
            list: sample_list(phones),
        }
    }

    struct Rig {
        c: Controller,
        t: Instant,
        uuid: &'static str,
    }

    impl Rig {
        fn new(descriptor: Vec<u8>, session: bool) -> Self {
            let display = Display {
                uuid: "main".into(),
                width_pixels: 800,
                height_pixels: 480,
                ..Default::default()
            };
            let device = HidDevice {
                uuid: "dev".into(),
                display_uuid: "main".into(),
                hid_descriptor: descriptor.into(),
                ..Default::default()
            };
            let mut c = Controller::negotiate(&display, &[device]).unwrap();
            c.set_status(Status {
                kernel_pairing_window: Some(false),
                ..Status::default()
            });
            c.set_phones(Some(snapshot(1, 4)));
            if session {
                c.activate_session();
            } else {
                c.activate();
            }
            Self { c, t: Instant::now(), uuid: "dev" }
        }
        fn knob(session: bool) -> Self {
            Self::new(catplay_hid::KnobMinimalReport::descriptor().into(), session)
        }
        fn touch() -> Self {
            Self::new(catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into(), false)
        }
        fn tick(&mut self) -> Instant {
            self.t += Duration::from_millis(5);
            self.t
        }
        /// Delivers whatever the car screen should show now.
        fn present(&mut self) {
            let now = self.tick();
            if let Some(view) = self.c.phones_view() {
                self.c.phones_presented(&view, now);
            } else if let Some(view) = self.c.view() {
                self.c.presented(view, now);
            } else if let Some(screen) = self.c.session_screen() {
                self.c.session_presented(screen, now);
            }
            self.tick();
        }
        /// Returns true when the idle path asked to open kernel pairing.
        fn send(&mut self, report: &[u8]) -> bool {
            let t = self.tick();
            if self.c.session_engaged() {
                self.c.session_input(self.uuid, report, Some(t), t);
                false
            } else {
                self.c.input(self.uuid, report, Some(t), t)
            }
        }
        fn knob_press(&mut self, report: &[u8]) -> bool {
            self.send(&[0, 0]);
            let opened = self.send(report);
            self.send(&[0, 0]);
            opened
        }
        fn tap(&mut self, b: Rect) -> bool {
            let px = |n: u16, span: u32| (u32::from(n) * span / 1000) as u16;
            let (x, y) = (px(b.x + b.w / 2, 799), px(b.y + b.h / 2, 479));
            self.send(&catplay_hid::TouchScreenSingleReport::new(false, 0, 0).to_bytes());
            self.send(&catplay_hid::TouchScreenSingleReport::new(true, x, y).to_bytes());
            self.send(&catplay_hid::TouchScreenSingleReport::new(false, x, y).to_bytes())
        }
        fn picker_open(&self) -> bool {
            self.c.phones_view().is_some()
        }
        fn labels(&self) -> Vec<String> {
            self.c.phones_view().unwrap().lines.iter().map(|l| l.label.clone()).collect()
        }
    }

    const SELECT: [u8; 2] = [1, 0];
    const NEXT: [u8; 2] = [0, 1];

    /// Idle: Home -> Connections.
    fn to_connections(r: &mut Rig) {
        r.present();
        r.knob_press(&SELECT);
        r.present();
        assert_eq!(r.c.view().unwrap().page, Page::Connections);
    }

    #[test]
    fn idle_knob_opens_the_picker_and_a_switch_needs_fresh_confirmed_screens() {
        let mut r = Rig::knob(false);
        to_connections(&mut r);
        assert!(!r.knob_press(&SELECT), "the phone row opens the picker, not kernel pairing");
        assert!(r.picker_open());
        assert_eq!(r.c.view(), None);
        // The picker was not drawn yet: Select does nothing.
        r.knob_press(&SELECT);
        assert!(r.labels().contains(&"Phones".to_string()));
        r.present();
        r.knob_press(&SELECT); // phone 1
        r.present();
        assert_eq!(r.c.phones_view().unwrap().lines[0].label, "Phone 1");
        r.knob_press(&SELECT); // Switch to this phone
        r.present();
        assert!(r.labels().contains(&"Switch phone?".to_string()));
        r.knob_press(&NEXT);
        // The focus moved but that picture was not drawn: no action yet.
        r.knob_press(&SELECT);
        assert_eq!(r.c.take_phone_action(), None);
        r.present();
        r.knob_press(&SELECT);
        let action = r.c.take_phone_action().expect("switch");
        assert_eq!((action.kind, action.id, action.generation), (ActionKind::Switch, Some(PhoneId(sample_mac(1))), 1));
        assert_eq!(r.c.take_phone_action(), None, "single use");
    }

    #[test]
    fn knob_can_leave_connections_without_opening_the_picker() {
        let mut r = Rig::knob(false);
        to_connections(&mut r);
        r.knob_press(&NEXT);
        r.present();
        r.knob_press(&SELECT);
        assert!(!r.picker_open());
        assert_eq!(r.c.view().unwrap().page, Page::Home);
    }

    #[test]
    fn a_new_list_under_a_confirmation_asks_again_and_no_list_closes_the_picker() {
        let mut r = Rig::knob(false);
        to_connections(&mut r);
        r.knob_press(&SELECT);
        r.present();
        r.knob_press(&SELECT);
        r.present();
        r.knob_press(&SELECT);
        r.present();
        r.knob_press(&NEXT);
        r.present();
        // The phone list changed between the drawn confirmation and Select.
        r.c.set_phones(Some(snapshot(2, 5)));
        r.knob_press(&SELECT);
        assert_eq!(r.c.take_phone_action(), None);
        assert!(!r.labels().contains(&"Switch phone?".to_string()), "back on the phone's actions");
        r.c.set_phones(None);
        assert!(!r.picker_open());
        assert!(r.c.view().is_some());
    }

    #[test]
    fn touch_opens_the_picker_from_the_phone_row_and_pairing_stays_reachable() {
        let mut r = Rig::touch();
        r.present();
        r.tap(DETAIL[0]); // Home: Connections row
        r.present();
        assert_eq!(r.c.view().unwrap().page, Page::Connections);
        assert!(!r.tap(DETAIL[0]));
        assert!(r.picker_open());
        r.present();
        assert!(r.tap(super::super::phones::PAIR), "Pair new phone opens kernel pairing");
        assert!(!r.picker_open());
    }

    #[test]
    fn in_a_session_the_picker_opens_without_pairing() {
        let mut r = Rig::knob(true);
        r.present();
        r.knob_press(&NEXT); // Back to car
        r.knob_press(&NEXT); // Connections
        r.present();
        r.knob_press(&SELECT);
        r.present();
        r.knob_press(&SELECT);
        assert!(r.picker_open());
        let labels = r.labels();
        assert!(!labels.iter().any(|l| l == "Pair new phone" || l == "Pairing open"), "{labels:?}");
        r.present();
        r.knob_press(&SELECT);
        r.present();
        assert_eq!(r.c.phones_view().unwrap().lines[0].label, "Phone 1");
    }
}

#[cfg(test)]
mod layout_designer_tests {
    use super::*;
    use crate::ui::native_dashboard::{designer::BUTTONS, menu::Page, layout::ROWS};
    use catplay_fb::split_screen::SplitMode;

    const FULLSCREEN: usize = 0;
    const WIDGETS_RIGHT: usize = 1;
    const WIDGETS_LEFT: usize = 2;
    const SMALLER: usize = 4;
    const CANCEL: usize = 8;
    const APPLY: usize = 9;

    struct Rig {
        c: Controller,
        t: Instant,
        touch: bool,
    }
    impl Rig {
        fn new(touch: bool, enabled: bool) -> Self {
            let display = Display {
                uuid: "main".into(),
                width_pixels: 800,
                height_pixels: 480,
                ..Default::default()
            };
            let descriptor: Vec<u8> = if touch {
                catplay_hid::TouchScreenSingleReport::descriptor(799, 479).into()
            } else {
                catplay_hid::KnobMinimalReport::descriptor().into()
            };
            let device = HidDevice {
                uuid: "dev".into(),
                display_uuid: "main".into(),
                hid_descriptor: descriptor.into(),
                ..Default::default()
            };
            let mut c = Controller::negotiate(&display, &[device]).unwrap();
            if enabled {
                c.enable_layout_designer();
            }
            c.activate();
            let mut rig = Self { c, t: Instant::now(), touch };
            rig.present();
            rig
        }
        fn present(&mut self) {
            self.t += Duration::from_millis(5);
            match self.c.designer_view() {
                Some(view) => self.c.designer_presented(&view, self.t),
                None => self.c.presented(self.c.view().unwrap(), self.t),
            }
            self.t += Duration::from_millis(5);
        }
        fn send(&mut self, report: &[u8]) {
            self.t += Duration::from_millis(1);
            self.c.input("dev", report, Some(self.t), self.t);
        }
        fn knob(&mut self, report: &[u8]) {
            assert!(!self.touch);
            self.send(&[0, 0]);
            self.send(report);
        }
        fn press(&mut self) {
            self.knob(&[1, 0]);
        }
        fn next(&mut self) {
            self.knob(&[0, 1]);
            self.present();
        }
        fn tap(&mut self, b: Rect) {
            assert!(self.touch);
            let x = (u32::from(b.x + b.w / 2) * 800 / 1000) as u16;
            let y = (u32::from(b.y + b.h / 2) * 480 / 1000) as u16;
            for down in [false, true, false] {
                self.send(&catplay_hid::TouchScreenSingleReport::new(down, x, y).to_bytes());
            }
        }
        fn tap_button(&mut self, i: usize) {
            self.tap(BUTTONS[i].0);
            self.present();
        }
        /// Turn the knob to a button, then press it.
        fn choose(&mut self, i: usize) {
            for _ in 0..BUTTONS.len() {
                if self.c.designer_view().unwrap().focus == i {
                    self.press();
                    if self.c.designer_view().is_some() {
                        self.present();
                    }
                    return;
                }
                self.next();
            }
            panic!("button {i} is not reachable");
        }
        fn to_about(&mut self) {
            if self.touch {
                self.tap(ROWS[2]);
            } else {
                self.next();
                self.next();
                self.press();
            }
            self.present();
            assert_eq!(self.c.view().unwrap().page, Page::About);
        }
        fn designer_row(&self) -> Option<&'static str> {
            let line = self.c.view().unwrap().lines[3]?;
            assert_eq!(line.label, "Layout designer");
            Some(line.value)
        }
    }

    #[test]
    fn flag_off_offers_nothing_and_about_keeps_its_behavior() {
        let mut r = Rig::new(false, false);
        r.to_about();
        assert_eq!(r.designer_row(), None);
        r.press();
        assert!(r.c.designer_view().is_none());
        // As before this feature, a knob press does nothing on About.
        assert_eq!(r.c.view().unwrap().page, Page::About);

        let mut r = Rig::new(true, false);
        r.to_about();
        r.tap(DETAIL[2]);
        assert!(r.c.designer_view().is_none());
        assert_eq!(r.c.take_applied_layout(), None);
    }

    #[test]
    fn knob_picks_resizes_and_applies_once() {
        let mut r = Rig::new(false, true);
        r.to_about();
        assert_eq!(r.designer_row(), Some("Fullscreen"));
        r.press();
        r.present();
        assert_eq!(r.c.view(), None);
        r.choose(WIDGETS_RIGHT);
        r.choose(SMALLER);
        let view = r.c.designer_view().unwrap();
        assert_eq!(view.layout.carplay_rect().width, 584);
        assert_eq!(r.c.take_applied_layout(), None);
        r.choose(APPLY);
        assert!(r.c.designer_view().is_none());
        let applied = r.c.take_applied_layout().unwrap();
        assert_eq!((applied.mode, applied.strip), (SplitMode::Side, Some(216)));
        assert_eq!(r.c.take_applied_layout(), None);
        r.present();
        assert_eq!(r.designer_row(), Some("Widgets right"));
    }

    #[test]
    fn cancel_keeps_the_applied_layout() {
        let mut r = Rig::new(true, true);
        r.to_about();
        r.tap(DETAIL[2]);
        r.present();
        r.tap_button(WIDGETS_LEFT);
        assert_eq!(r.c.designer_view().unwrap().layout.carplay_rect().x, 200);
        r.tap_button(APPLY);
        assert!(r.c.take_applied_layout().is_some());

        r.tap(DETAIL[2]);
        r.present();
        r.tap_button(FULLSCREEN);
        assert_eq!(r.c.designer_view().unwrap().layout.strip_rect(), None);
        r.tap_button(CANCEL);
        assert!(r.c.designer_view().is_none());
        assert_eq!(r.c.take_applied_layout(), None);
        assert_eq!(r.designer_row(), Some("Widgets left"));
    }

    #[test]
    fn unshown_stale_and_foreign_input_cannot_apply() {
        let mut r = Rig::new(false, true);
        r.to_about();
        r.press();
        // Opened but never drawn.
        r.press();
        r.present();
        r.choose(WIDGETS_RIGHT);
        while r.c.designer_view().unwrap().focus != APPLY {
            r.next();
        }
        r.knob(&[0, 1]);
        // The focus moved on but that screen has not been drawn yet.
        r.press();
        assert_eq!(r.c.take_applied_layout(), None);
        r.present();
        r.send(&[0, 0]);
        r.t += Duration::from_millis(1);
        assert!(!r.c.input("other", &[1, 0], Some(r.t), r.t));
        assert!(!r.c.input("dev", &[1, 0], None, r.t));
        assert!(r.c.designer_view().is_some());
        assert_eq!(r.c.take_applied_layout(), None);
    }

    #[test]
    fn knob_still_reaches_the_preview_and_back() {
        let mut r = Rig::new(false, true);
        r.c.set_status(Status { preview_available: true, ..Status::default() });
        r.to_about();
        r.next();
        r.press();
        assert!(r.c.designer_view().is_none());
        assert!(r.c.take_preview());
        r.present();
        r.next();
        r.press();
        assert_eq!(r.c.view().unwrap().page, Page::Home);
    }

    #[test]
    fn sessions_never_offer_the_designer() {
        let mut r = Rig::new(false, true);
        r.c.deactivate();
        r.c.activate_session();
        assert!(r.c.designer_view().is_none());
        assert!(r.c.view().is_none());
    }

    /// A config file in a directory of its own, removed on drop.
    struct Config(PathBuf);
    impl Config {
        const BODY: &str = "# keep\n[split_screen]\nsplit_mode = \"off\" # mine\n";

        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("catplay-designer-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("catplay.conf");
            std::fs::write(&path, Self::BODY).unwrap();
            Self(path)
        }
        fn text(&self) -> String {
            std::fs::read_to_string(&self.0).unwrap()
        }
        fn rig(&self) -> Rig {
            let mut r = Rig::new(false, true);
            r.c.set_layout_config(self.0.clone());
            r.to_about();
            r
        }
    }
    impl Drop for Config {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn open_and_choose(r: &mut Rig, buttons: &[usize]) {
        r.press();
        r.present();
        for &button in buttons {
            r.choose(button);
        }
        assert!(r.c.designer_view().is_none());
        r.present();
    }

    #[test]
    fn loaded_layout_is_handed_to_overlay_once() {
        let config = Config::new("startup");
        std::fs::write(
            &config.0,
            "[split_screen]\nsplit_mode = \"side\"\nsplit_widgets = \"clock,audio\"\n",
        )
        .unwrap();
        let mut r = config.rig();
        assert_eq!(r.c.take_initial_layout(), layout_config::load(&config.0));
        assert_eq!(r.c.take_initial_layout(), None);
        assert_eq!(r.c.take_applied_layout(), None);
        assert_eq!(r.designer_row(), Some("Widgets right"));
    }

    #[test]
    fn apply_is_saved_and_a_new_controller_starts_from_it() {
        let config = Config::new("apply");
        let mut r = config.rig();
        open_and_choose(&mut r, &[WIDGETS_RIGHT, SMALLER, APPLY]);
        assert_eq!(r.designer_row(), Some("Widgets right"));
        let applied = r.c.take_applied_layout().unwrap();
        assert_eq!(layout_config::load(&config.0), Some(applied));
        assert!(config.text().starts_with("# keep\n[split_screen]\n"));
        assert!(config.text().contains("split_mode = \"side\" # mine\n"));

        let mut r = config.rig();
        assert_eq!(r.designer_row(), Some("Widgets right"));
        r.press();
        r.present();
        assert_eq!(r.c.designer_view().unwrap().layout.carplay_rect().width, 584);
    }

    #[test]
    fn cancel_and_back_write_nothing() {
        let config = Config::new("cancel");
        let mut r = config.rig();
        open_and_choose(&mut r, &[WIDGETS_RIGHT, CANCEL]);
        r.press();
        r.present();
        r.choose(WIDGETS_LEFT);
        r.c.deactivate();
        assert_eq!(config.text(), Config::BODY);
    }

    #[test]
    fn a_failed_save_is_reported_and_not_fatal() {
        use std::os::unix::fs::PermissionsExt;

        let config = Config::new("failed");
        std::fs::set_permissions(&config.0, std::fs::Permissions::from_mode(0o400)).unwrap();
        let mut r = config.rig();
        open_and_choose(&mut r, &[WIDGETS_RIGHT, APPLY]);
        assert_eq!(r.designer_row(), Some("Not saved: read-only"));
        // The session still uses the layout.
        assert!(r.c.take_applied_layout().is_some());
        assert_eq!(config.text(), Config::BODY);

        std::fs::remove_file(&config.0).unwrap();
        open_and_choose(&mut r, &[WIDGETS_LEFT, APPLY]);
        assert_eq!(r.designer_row(), Some("Not saved: no config"));
        assert!(!config.0.exists());

        // The next successful save clears the message.
        std::fs::write(&config.0, Config::BODY).unwrap();
        open_and_choose(&mut r, &[WIDGETS_RIGHT, APPLY]);
        assert_eq!(r.designer_row(), Some("Widgets right"));
    }
}
