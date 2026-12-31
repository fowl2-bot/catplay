// Session-scoped admission and input routing. Experimental: full main display,
// one unambiguous supported HID device, and timestamped input only.
//
// Device selection: a candidate is bound to the main display, has a UUID unique
// among all HID devices and has a supported descriptor. A sole candidate wins.
// Several candidates are narrowed to the display's declared input kind (touch or
// knob), and exactly one must remain. Names and list order never break a tie.
use super::{
    hid::Decoder,
    layout::{Geometry, Rect},
    menu::{Context, Event, Input, Menu, Owner},
    presentation::{PhoneState, Status, View},
};
use catplay_carplay::msg::{Display, DisplayFeature, HidDevice, PrimaryInputDevice, StreamType};
use std::time::{Duration, Instant};

pub const PAIR_CONFIRM: Rect = Rect {
    x: 60,
    y: 670,
    w: 880,
    h: 210,
};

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
    confirm_pressed: bool,
    pair_start_pressed: bool,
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
        })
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
            confirm_pressed: false,
            pair_start_pressed: false,
        });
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

    pub fn activate_menu(&mut self) {
        if self.active.as_ref().is_some_and(|a| a.pairing.is_some()) {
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
                None
            }
            Input::Move(x, y) => {
                a.confirm_pressed &= PAIR_CONFIRM.contains(x, y);
                None
            }
            Input::Up(x, y) if a.confirm_pressed && PAIR_CONFIRM.contains(x, y) => Some(true),
            _ => {
                a.confirm_pressed = false;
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
        if active.pairing.is_some() {
            return None;
        }
        let (page, focus) = active.menu.view();
        Some(View::new(page, focus, self.status))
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
            a.pair_start_pressed = false;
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
            let pair_action = desired.is_some_and(|v| v.page == super::menu::Page::Connections)
                && self.status.kernel_pairing_window == Some(false);
            let bounds = super::presentation::DETAIL[3];
            let mut open = false;
            if pair_action && current_view {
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
            a.menu.apply(event);
            if open {
                // Force fresh neutral input before a subsequent action.
                a.decoder.cancel();
                return true;
            }
        } else {
            a.pair_start_pressed = false;
            a.menu.apply(Event {
                context: a.context,
                input: Input::Cancel,
            });
        }
        false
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
            let report = catplay_hid::TouchScreenSingleReport::new(down, 100, y).to_bytes();
            assert_eq!(
                c.pairing_input(1, "knob", &report, Some(when), when),
                if i == 5 { Some(true) } else { None }
            );
        }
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
        let r = |down, y| catplay_hid::TouchScreenSingleReport::new(down, 100, y).to_bytes();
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
