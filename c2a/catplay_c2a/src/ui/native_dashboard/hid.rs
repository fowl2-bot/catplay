// Strict known-descriptor profiles, not a general HID parser.
// Only a negotiated exact descriptor can select a report layout.
use super::{
    layout::Geometry,
    menu::{Context, Event, Input, Owner},
};
use catplay_hid::{KnobMinimalReport, KnobReport, TouchScreenSingleCancelReport, TouchScreenSingleReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Knob { extended: bool },
    Touch { max_x: u16, max_y: u16, cancel: bool },
}
impl Profile {
    fn from_descriptor(d: &[u8]) -> Option<Self> {
        if d == KnobReport::descriptor() {
            return Some(Self::Knob { extended: true });
        }
        if d == KnobMinimalReport::descriptor() {
            return Some(Self::Knob { extended: false });
        }
        // KnobBasicReport has an inconsistent count in its descriptor; reject it.
        for (len, x, y, cancel) in [(62, 0x27, 0x34, false), (66, 0x2b, 0x38, true)] {
            if d.len() != len {
                continue;
            }
            let max_x = u16::from_le_bytes([d[x], d[x + 1]]);
            let max_y = u16::from_le_bytes([d[y], d[y + 1]]);
            if max_x == 0 || max_y == 0 || max_x > 32767 || max_y > 32767 {
                return None;
            }
            let equal = if cancel {
                d == TouchScreenSingleCancelReport::descriptor(max_x, max_y)
            } else {
                d == TouchScreenSingleReport::descriptor(max_x, max_y)
            };
            if equal {
                return Some(Self::Touch { max_x, max_y, cancel });
            }
        }
        None
    }
}

// Must be recreated on screen owner, negotiated geometry or descriptor change.
// UUIDs are borrowed only during admission; bounded copies are retained.
pub struct Decoder {
    context: Context,
    device_uuid: String,
    display_uuid: String,
    profile: Profile,
    geometry: Geometry,
    display_w: u32,
    display_h: u32,
    armed: bool,
    pressed: bool,
    buttons: u8,
}

impl Decoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        context: Context,
        device_uuid: &str,
        display_uuid: &str,
        descriptor: &[u8],
        display_w: u32,
        display_h: u32,
        geometry: Geometry,
    ) -> Option<Self> {
        if context.owner != Owner::Dashboard
            || device_uuid.is_empty()
            || display_uuid.is_empty()
            || device_uuid.len() > 128
            || display_uuid.len() > 128
            || display_w == 0
            || display_h == 0
            || !geometry.fits(display_w, display_h)
        {
            return None;
        }
        Some(Self {
            context,
            device_uuid: device_uuid.into(),
            display_uuid: display_uuid.into(),
            profile: Profile::from_descriptor(descriptor)?,
            geometry,
            display_w,
            display_h,
            armed: false,
            pressed: false,
            buttons: 0,
        })
    }

    pub(super) fn is_touch(&self) -> bool {
        matches!(self.profile, Profile::Touch { .. })
    }

    pub(super) fn cancel(&mut self) -> Input {
        self.armed = false;
        self.pressed = false;
        self.buttons = 0;
        Input::Cancel
    }

    // An unrecognized origin must not mutate the current device's capture state.
    pub fn decode(&mut self, context: Context, device_uuid: &str, display_uuid: &str, report: &[u8]) -> Option<Event> {
        if context != self.context || device_uuid != self.device_uuid || display_uuid != self.display_uuid {
            return None;
        }
        let input = match self.profile {
            Profile::Knob { extended } => self.knob(extended, report),
            Profile::Touch { max_x, max_y, cancel } => self.touch(max_x, max_y, cancel, report),
        }?;
        Some(Event { context, input })
    }

    fn knob(&mut self, extended: bool, r: &[u8]) -> Option<Input> {
        let mask = if extended { 7 } else { 1 };
        if r.len() != if extended { 4 } else { 2 } || r[0] & !mask != 0 {
            return Some(self.cancel());
        }
        let wheel = r[r.len() - 1] as i8;
        if wheel == i8::MIN || (extended && (r[1] == 128 || r[2] == 128)) {
            return Some(self.cancel());
        }
        // Ignore absolute joystick X/Y, not interpreted as wheel motion.
        let buttons = r[0];
        if !self.armed {
            if buttons == 0 && wheel == 0 {
                self.armed = true;
            }
            return None;
        }
        let rising = buttons & !self.buttons;
        self.buttons = buttons;
        if buttons.count_ones() > 1 || (buttons != 0 && wheel != 0) {
            return Some(self.cancel());
        }
        match rising {
            1 => Some(Input::Select),
            2 => Some(Input::Home),
            4 => Some(Input::Back),
            _ if buttons == 0 && wheel > 0 => Some(Input::Next),
            _ if buttons == 0 && wheel < 0 => Some(Input::Previous),
            _ => None,
        }
    }

    fn touch(&mut self, max_x: u16, max_y: u16, cancel: bool, r: &[u8]) -> Option<Input> {
        if r.len() != 5 || r[0] & !(if cancel { 3 } else { 1 }) != 0 || r[0] & 2 != 0 {
            return Some(self.cancel());
        }
        let x = u16::from_le_bytes([r[1], r[2]]);
        let y = u16::from_le_bytes([r[3], r[4]]);
        let down = r[0] & 1 != 0;
        if x > max_x || y > max_y {
            return Some(self.cancel());
        }
        if !self.armed {
            if !down {
                self.armed = true;
            }
            return None;
        }
        let px = (u64::from(x) * u64::from(self.display_w - 1) / u64::from(max_x)) as u32;
        let py = (u64::from(y) * u64::from(self.display_h - 1) / u64::from(max_y)) as u32;
        let Some((nx, ny)) = self.geometry.normalize(px, py) else {
            return Some(self.cancel());
        };
        let input = match (self.pressed, down) {
            (false, true) => Some(Input::Down(nx, ny)),
            (true, true) => Some(Input::Move(nx, ny)),
            (true, false) => Some(Input::Up(nx, ny)),
            (false, false) => None,
        };
        self.pressed = down;
        input
    }
}

#[cfg(test)]
mod tests {
    use super::super::menu::{Menu, Page};
    use super::*;
    fn context() -> Context {
        Context {
            owner: Owner::Dashboard,
            epoch: 7,
            display: 2,
            device: 3,
        }
    }
    fn decoder(d: &[u8]) -> Option<Decoder> {
        Decoder::new(
            context(),
            "device",
            "display",
            d,
            1000,
            1000,
            Geometry::new(1000, 1000, 0, 0, 1000, 1000).unwrap(),
        )
    }
    fn fire(d: &mut Decoder, r: &[u8]) -> Option<Input> {
        d.decode(context(), "device", "display", r).map(|e| e.input)
    }
    #[test]
    fn rejects_unknown_and_malformed_descriptors() {
        assert!(decoder(&catplay_hid::KnobBasicReport::descriptor()).is_none());
        assert!(decoder(&TouchScreenSingleReport::descriptor(0, 999)).is_none());
        let d = TouchScreenSingleReport::descriptor(999, 999);
        for i in 0..d.len() {
            if [0x27, 0x28, 0x34, 0x35].contains(&i) {
                continue;
            }
            let mut bad = d;
            bad[i] ^= 1;
            assert!(decoder(&bad).is_none());
        }
        for n in 0..d.len() {
            assert!(decoder(&d[..n]).is_none());
        }
    }
    #[test]
    fn rotary_edges_and_neutral_after_fault() {
        let mut d = decoder(&KnobMinimalReport::descriptor()).unwrap();
        assert_eq!(fire(&mut d, &[1, 0]), None); // held at entry
        assert_eq!(fire(&mut d, &[0, 0]), None);
        assert_eq!(fire(&mut d, &[0, 1]), Some(Input::Next));
        assert_eq!(fire(&mut d, &[0, 255]), Some(Input::Previous));
        assert_eq!(fire(&mut d, &[1, 0]), Some(Input::Select));
        assert_eq!(fire(&mut d, &[1, 0]), None);
        assert_eq!(fire(&mut d, &[4, 0]), Some(Input::Cancel));
        assert_eq!(fire(&mut d, &[1, 0]), None);
        fire(&mut d, &[0, 0]);
        assert_eq!(fire(&mut d, &[1, 0]), Some(Input::Select));
    }
    #[test]
    fn extended_knob_navigation_and_ambiguity() {
        let mut d = decoder(&KnobReport::descriptor()).unwrap();
        fire(&mut d, &[0, 0, 0, 0]);
        assert_eq!(fire(&mut d, &[2, 0, 0, 0]), Some(Input::Home));
        fire(&mut d, &[0, 0, 0, 0]);
        assert_eq!(fire(&mut d, &[4, 0, 0, 0]), Some(Input::Back));
        assert_eq!(fire(&mut d, &[3, 0, 0, 0]), Some(Input::Cancel));
        fire(&mut d, &[0, 0, 0, 0]);
        assert_eq!(fire(&mut d, &[0, 1, 2, 0]), None);
    }
    #[test]
    fn negotiated_touch_to_menu_end_to_end() {
        let mut d = decoder(&TouchScreenSingleReport::descriptor(999, 999)).unwrap();
        let mut m = Menu::new(context());
        for (down, x, y) in [(false, 100, 450), (true, 100, 450), (false, 100, 450)] {
            if let Some(e) = d.decode(context(), "device", "display", &TouchScreenSingleReport::new(down, x, y).to_bytes()) {
                m.apply(e);
            }
        }
        assert_eq!(m.view(), (Page::Diagnostics, 1));
    }
    #[test]
    fn cancel_and_wrong_origin_never_select() {
        let mut d = decoder(&TouchScreenSingleCancelReport::descriptor(999, 999)).unwrap();
        let mut m = Menu::new(context());
        let report = |a, b| TouchScreenSingleCancelReport::new(a, b, 100, 450).to_bytes();
        fire(&mut d, &report(false, false));
        m.apply(
            d.decode(context(), "device", "display", &report(true, false))
                .unwrap(),
        );
        assert!(
            d.decode(Context { epoch: 6, ..context() }, "device", "display", &report(false, false))
                .is_none()
        );
        assert!(
            d.decode(context(), "other", "display", &report(false, false))
                .is_none()
        );
        assert!(
            d.decode(context(), "device", "other", &report(false, false))
                .is_none()
        );
        m.apply(
            d.decode(context(), "device", "display", &report(false, true))
                .unwrap(),
        );
        assert_eq!(fire(&mut d, &report(false, false)), None);
        assert_eq!(m.view(), (Page::Home, 1));
    }
    #[test]
    fn truncated_and_outside_touch_cancel() {
        let mut d = Decoder::new(
            context(),
            "device",
            "display",
            &TouchScreenSingleReport::descriptor(999, 999),
            1000,
            1000,
            Geometry::new(1000, 1000, 100, 100, 800, 800).unwrap(),
        )
        .unwrap();
        fire(&mut d, &[0, 0, 0, 0, 0]);
        assert_eq!(
            fire(&mut d, &TouchScreenSingleReport::new(true, 100, 450).to_bytes()),
            Some(Input::Down(0, 437))
        );
        assert_eq!(
            fire(&mut d, &TouchScreenSingleReport::new(true, 99, 450).to_bytes()),
            Some(Input::Cancel)
        );
        assert_eq!(fire(&mut d, &TouchScreenSingleReport::new(true, 100, 450).to_bytes()), None);
        assert_eq!(fire(&mut d, &[0]), Some(Input::Cancel));
    }
}
