//! Stable two-slot native pointer mapping; no protocol or OS side effects.
use crate::{Viewport, win_pointer::{PointerEvent, PointerKind, PointerPhase}};
use catplay_hid::{TouchContact, TouchScreenMultiReport};

/// Mouse fallback for a multi-advertised session: 12-byte report with slot 0 only.
pub fn mouse_fallback_multi(single: [u8; 5]) -> [u8; 12] {
    [0, single[0], single[1], single[2], single[3], single[4], 1, 0, 0, 0, 0, 0]
}

#[derive(Default)]
pub struct MultiTouch {
    ids: [Option<u32>; 2],
    contacts: [TouchContact; 2],
}

impl MultiTouch {
    pub fn active(&self) -> bool { self.ids.iter().any(Option::is_some) }

    pub fn event(&mut self, viewport: Viewport, event: PointerEvent) -> Option<[u8; 12]> {
        if !matches!(event.kind, PointerKind::Touch | PointerKind::Pen) { return None; }
        let existing = self.ids.iter().position(|id| *id == Some(event.id));
        let index = match event.phase {
            PointerPhase::Down => {
                if existing.is_some() { return None; }
                let index = self.ids.iter().position(Option::is_none)?;
                let (x, y) = viewport.map(event.x, event.y, false)?;
                self.ids[index] = Some(event.id);
                self.contacts[index] = TouchContact { down: true, x, y };
                index
            }
            _ => existing?,
        };
        let contact = &mut self.contacts[index];
        match event.phase {
            PointerPhase::Down => (),
            PointerPhase::Update => {
                let Some((x, y)) = viewport.map(event.x, event.y, true) else { return None; };
                if (contact.x, contact.y) == (x, y) { return None; }
                (contact.x, contact.y) = (x, y);
            }
            PointerPhase::Up | PointerPhase::Cancel => {
                if event.phase == PointerPhase::Up {
                    if let Some((x, y)) = viewport.map(event.x, event.y, true) { (contact.x, contact.y) = (x, y); }
                }
                contact.down = false;
                self.ids[index] = None;
            }
        }
        Some(TouchScreenMultiReport(self.contacts).to_bytes())
    }

    pub fn cancel(&mut self) -> Option<[u8; 12]> {
        if !self.active() { return None; }
        self.ids = [None; 2];
        for c in &mut self.contacts { c.down = false; }
        Some(TouchScreenMultiReport(self.contacts).to_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(id: u32, phase: PointerPhase, x: f64) -> PointerEvent {
        PointerEvent { id, phase, x, y: 200., kind: PointerKind::Touch }
    }
    fn vp() -> Viewport { Viewport::new((800, 480), (800, 480)) }
    #[test]
    fn pinch_stable_slots_release_out_of_order_and_reuse() {
        let mut t = MultiTouch::default();
        let mut apply = |id, phase, x| t.event(vp(), event(id, phase, x));
        assert_eq!(apply(700, PointerPhase::Down, 200.).unwrap()[1], 1);
        let both = apply(45, PointerPhase::Down, 600.).unwrap();
        assert_eq!((both[1], both[7]), (1, 1));
        assert!(apply(99, PointerPhase::Down, 400.).is_none());
        let a = apply(700, PointerPhase::Update, 300.).unwrap();
        let b = apply(45, PointerPhase::Update, 500.).unwrap();
        assert_eq!(&a[2..4], &300u16.to_le_bytes());
        assert_eq!(&b[8..10], &500u16.to_le_bytes());
        let released = apply(700, PointerPhase::Up, 310.).unwrap();
        assert_eq!((released[1], released[7]), (0, 1));
        assert!(apply(99, PointerPhase::Update, 450.).is_none());
        assert_eq!(apply(101, PointerPhase::Down, 100.).unwrap()[7], 1);
        let cancelled = t.cancel().unwrap();
        assert_eq!((cancelled[1], cancelled[7]), (0, 0));
        assert!(!t.active());
        assert!(t.event(vp(), event(45, PointerPhase::Update, 400.)).is_none());
    }
    #[test]
    fn down_outside_viewport_never_enters_on_update() {
        let mut t = MultiTouch::default();
        assert!(t.event(vp(), event(1, PointerPhase::Down, -1.)).is_none());
        assert!(t.event(vp(), event(1, PointerPhase::Update, 200.)).is_none());
        assert!(t.cancel().is_none());
    }

    #[test]
    fn mouse_does_not_occupy_native_touch_slots() {
        let mut t = MultiTouch::default();
        let mouse = PointerEvent { id: u32::MAX, phase: PointerPhase::Down, x: 100., y: 200., kind: PointerKind::Mouse };
        assert!(t.event(vp(), mouse).is_none());
        assert!(!t.active());
        let first = t.event(vp(), event(700, PointerPhase::Down, 200.)).unwrap();
        assert_eq!(first[1], 1);
        let second = t.event(vp(), event(45, PointerPhase::Down, 600.)).unwrap();
        assert_eq!((second[1], second[7]), (1, 1));
        assert!(t.event(vp(), PointerEvent { id: u32::MAX, phase: PointerPhase::Update, x: 150., y: 200., kind: PointerKind::Mouse }).is_none());
        assert_eq!((second[1], second[7]), (1, 1));
    }

    #[test]
    fn mouse_fallback_multi_report_is_12_byte_slot0_only() {
        let single = catplay_hid::TouchScreenSingleReport::new(true, 100, 200).to_bytes();
        let report = super::mouse_fallback_multi(single);
        assert_eq!(report.len(), 12);
        assert_eq!(&report[0..6], &[0, 1, 100, 0, 200, 0]);
        assert_eq!(&report[6..12], &[1, 0, 0, 0, 0, 0]);
        let released = super::mouse_fallback_multi(catplay_hid::TouchScreenSingleReport::new(false, 100, 200).to_bytes());
        assert_eq!(released[1], 0);
        assert_eq!(released[7], 0);
    }
}
