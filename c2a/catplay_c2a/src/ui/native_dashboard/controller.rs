// Session-scoped admission and input routing. Experimental: full main display,
// one unambiguous supported HID device, and timestamped input only.
use super::{
    hid::Decoder,
    layout::Geometry,
    menu::{Context, Event, Input, Menu, Owner},
    presentation::{PhoneState, Status, View},
};
use catplay_carplay::msg::{Display, HidDevice, StreamType};
use std::time::{Duration, Instant};

pub struct Controller {
    device: HidDevice,
    width: u32,
    height: u32,
    active: Option<Active>,
    epoch: u64,
}
struct Active {
    decoder: Decoder,
    menu: Menu,
    context: Context,
    since: Option<Instant>,
    last: Option<Instant>,
    visible: Option<View>,
}

impl Controller {
    pub fn negotiate(display: &Display, devices: &[HidDevice]) -> Option<Self> {
        let (w, h) = (display.width_pixels, display.height_pixels);
        // The current UI renderer uses full-screen bounds. Never pretend a
        // dynamic/inset/secondary display has that geometry.
        if !matches!(display.stream_type, None | Some(StreamType::Screen))
            || display.view_areas.is_some()
            || display.initial_view_area.is_some()
            || display.uuid.is_empty()
            || display.uuid.len() > 128
            || w < 320
            || h < 240
            || w > 4096
            || h > 2160
            || devices.len() > 64
        {
            return None;
        }
        let geometry = Geometry::new(w, h, 0, 0, w, h)?;
        let context = Context {
            owner: Owner::Dashboard,
            epoch: 0,
            display: 0,
            device: 0,
        };
        let mut matches = devices.iter().filter(|d| {
            d.display_uuid == display.uuid
                && devices.iter().filter(|other| other.uuid == d.uuid).count() == 1
                && Decoder::new(context, &d.uuid, &d.display_uuid, d.hid_descriptor.as_ref(), w, h, geometry).is_some()
        });
        let device = matches.next()?.clone();
        if matches.next().is_some() {
            return None;
        }
        Some(Self {
            device,
            width: w,
            height: h,
            active: None,
            epoch: 0,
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
        });
    }
    pub fn deactivate(&mut self) {
        self.active = None;
    }
    fn status() -> Status {
        Status {
            phone: PhoneState::Disconnected,
            ..Status::default()
        }
    }
    pub fn view(&self) -> Option<View> {
        let (page, focus) = self.active.as_ref()?.menu.view();
        Some(View::new(page, focus, Self::status()))
    }
    pub fn presented(&mut self, view: View, now: Instant) {
        if self.view() != Some(view) {
            return;
        }
        if let Some(a) = self.active.as_mut() {
            a.since.get_or_insert(now);
            a.visible = Some(view);
        }
    }
    pub fn input(&mut self, uuid: &str, report: &[u8], timestamp: Option<Instant>, now: Instant) {
        let desired = self.view();
        let Some(a) = self.active.as_mut() else {
            return;
        };
        if uuid != self.device.uuid {
            return;
        }
        let (Some(t), Some(since)) = (timestamp, a.since) else {
            return;
        };
        if t < since || t > now || now.duration_since(t) > Duration::from_secs(2) || a.last.is_some_and(|last| t <= last) {
            return;
        }
        a.last = Some(t);
        let Some(event) = a
            .decoder
            .decode(a.context, uuid, &self.device.display_uuid, report)
        else {
            return;
        };
        // Do not select an unseen page/focus. Rotary motion can coalesce on the
        // home page; touch and select are gated by the last delivered view.
        let same_page = a
            .visible
            .zip(desired)
            .is_some_and(|(visible, desired)| visible.page == desired.page);
        let allowed = a.visible == desired
            || matches!(event.input, Input::Next | Input::Previous | Input::Cancel)
            || (same_page && matches!(event.input, Input::Down(..) | Input::Move(..) | Input::Up(..)));
        if allowed {
            a.menu.apply(event);
        } else {
            a.menu.apply(Event {
                context: a.context,
                input: Input::Cancel,
            });
        }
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
    #[test]
    fn negotiated_display_and_device_are_unambiguous() {
        let (mut display, device) = fixture();
        assert!(Controller::negotiate(&display, &[device.clone()]).is_some());
        assert!(Controller::negotiate(&display, &[device.clone(), device.clone()]).is_none());
        let mut second = device.clone();
        second.uuid = "second".into();
        assert!(Controller::negotiate(&display, &[device.clone(), second]).is_none());
        display.stream_type = Some(StreamType::AltScreen);
        assert!(Controller::negotiate(&display, &[device]).is_none());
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
