//! Offline pointer/touch input mapping for desktop receiver frontends.
//!
//! Direction: local window pointer/touch -> HID touch report bytes sent to the
//! connected phone/protocol session. This is the inverse of [`super::hid`],
//! which decodes HID reports received for the native dashboard.
//!
//! Reuses [`catplay_hid::TouchScreenSingleReport`] and enforces generation/
//! session safety so stale window events cannot emit reports after ownership or
//! negotiated display generation changes.
//!
//! # Native Windows touchscreen notes
//!
//! - `minifb` exposes mouse position/button state; it does not expose native
//!   Windows `WM_POINTER*`/touch contacts. Mouse-as-touch is therefore a
//!   compatibility path, not native touchscreen validation.
//! - Native touchscreen support on Windows should prefer `WM_POINTER`
//!   (`GetPointerInfo`/`GetPointerFrameInfo`) or `RegisterTouchWindow`/`WM_TOUCH`
//!   only as a fallback. A Win32 WndProc hook or a frontend that surfaces pointer
//!   IDs is required; minifb's default event loop does not provide this.
//! - Single touch is implemented here. Multitouch must remain gated until the
//!   negotiated HID/protocol descriptor and session policy explicitly support it.
//! - Coordinates are clamped only for an active contact that started inside the
//!   projected content area; a press that began outside must not become a touch
//!   when the pointer later moves inside.

use catplay_hid::TouchScreenSingleReport;

/// Negotiated HID/display coordinate space and projected window rectangle.
///
/// `window` is the physical client size in pixels. `display` is the HID logical
/// range advertised to the remote device/protocol. Letterboxing/pillarboxing is
/// removed before mapping into HID coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub window_w: u32,
    pub window_h: u32,
    pub display_w: u16,
    pub display_h: u16,
}

impl Viewport {
    /// Maps a window-local pixel position to HID coordinates.
    ///
    /// Returns `None` when geometry is invalid or the point is outside the
    /// projected content and `clamp` is false. When `clamp` is true, the mapped
    /// point is clamped to the projected content edge.
    pub fn map(self, x: f64, y: f64, clamp: bool) -> Option<(u16, u16)> {
        let ww = f64::from(self.window_w);
        let wh = f64::from(self.window_h);
        let dw = f64::from(self.display_w);
        let dh = f64::from(self.display_h);
        if ww <= 0.0 || wh <= 0.0 || dw <= 0.0 || dh <= 0.0 || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let scale = (ww / dw).min(wh / dh);
        let content_w = dw * scale;
        let content_h = dh * scale;
        let origin_x = (ww - content_w) / 2.0;
        let origin_y = (wh - content_h) / 2.0;
        let nx = (x - origin_x) / content_w;
        let ny = (y - origin_y) / content_h;
        if !clamp && (!(0.0..=1.0).contains(&nx) || !(0.0..=1.0).contains(&ny)) {
            return None;
        }
        let nx = nx.clamp(0.0, 1.0);
        let ny = ny.clamp(0.0, 1.0);
        Some(((nx * dw).round() as u16, (ny * dh).round() as u16))
    }
}

/// Local pointer event kind. Native Windows pointer injection can map
/// `WM_POINTERDOWN/UPDATE/UP/CAPTURECHANGED` into these variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerPhase {
    Down,
    Move,
    Up,
    /// Capture lost / pointer cancelled / window deactivated while active.
    Cancel,
}

/// A local pointer sample.
///
/// `pointer_id` is reserved for future multitouch support. Current policy
/// accepts only the active primary pointer; additional pointer IDs are ignored
/// while a contact is active unless they are the same pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerSample {
    pub generation: u64,
    pub pointer_id: u32,
    pub phase: PointerPhase,
    /// Window-local pixel position, if available. `Cancel` may omit it.
    pub position: Option<(f64, f64)>,
}

impl PointerSample {
    pub const fn new(generation: u64, pointer_id: u32, phase: PointerPhase, position: Option<(f64, f64)>) -> Self {
        Self {
            generation,
            pointer_id,
            phase,
            position,
        }
    }
}

/// Result of applying a pointer sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerOutcome {
    /// No HID report should be emitted.
    Ignored,
    /// A HID report should be sent.
    Emit([u8; 5]),
}

/// Single-touch pointer state with generation safety.
///
/// The session emits at most one active contact. A stale generation, inactive
/// session, lost focus/capture, or invalid/outside press is suppressed or
/// converted into a cancel for the previously active contact.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SingleTouchInput {
    generation: u64,
    /// Button/pointer is physically down for `pointer_id`, but may not have a
    /// valid contact (e.g. press began outside projected content).
    held: bool,
    /// A valid touch contact is active and `last` contains HID coordinates.
    active: bool,
    pointer_id: Option<u32>,
    last: Option<(u16, u16)>,
}

impl SingleTouchInput {
    pub const fn new(generation: u64) -> Self {
        Self {
            generation,
            held: false,
            active: false,
            pointer_id: None,
            last: None,
        }
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Advances the active generation. Any active contact is cancelled because
    /// the old report stream must not leak into the new session/display owner.
    pub fn set_generation(&mut self, generation: u64) -> PointerOutcome {
        if self.generation == generation {
            return PointerOutcome::Ignored;
        }
        self.generation = generation;
        self.cancel_active()
    }

    /// Clears state when the local window loses focus/capture or the remote
    /// session is no longer eligible to receive input.
    pub fn reset(&mut self) -> PointerOutcome {
        self.cancel_active()
    }

    fn cancel_active(&mut self) -> PointerOutcome {
        self.held = false;
        self.active = false;
        self.pointer_id = None;
        match self.last.take() {
            Some((x, y)) => PointerOutcome::Emit(TouchScreenSingleReport::new(false, x, y).to_bytes()),
            None => PointerOutcome::Ignored,
        }
    }

    fn emit_down(&mut self, pointer_id: u32, x: u16, y: u16) -> PointerOutcome {
        if self.last == Some((x, y)) && self.active && self.pointer_id == Some(pointer_id) {
            return PointerOutcome::Ignored;
        }
        self.held = true;
        self.active = true;
        self.pointer_id = Some(pointer_id);
        self.last = Some((x, y));
        PointerOutcome::Emit(TouchScreenSingleReport::new(true, x, y).to_bytes())
    }

    /// Applies a pointer sample.
    ///
    /// `session_active` must be false when the window is inactive, capture is
    /// unavailable, the remote session/generation is not current, or the
    /// frontend cannot safely route the report.
    pub fn apply(&mut self, viewport: Viewport, session_active: bool, sample: PointerSample) -> PointerOutcome {
        if sample.generation != self.generation {
            return PointerOutcome::Ignored;
        }
        if !session_active {
            return self.reset();
        }
        if let Some(active_id) = self.pointer_id {
            if sample.pointer_id != active_id {
                // Single-touch policy: ignore secondary pointers while a contact is active/held.
                return PointerOutcome::Ignored;
            }
        }

        match sample.phase {
            PointerPhase::Cancel => self.cancel_active(),
            PointerPhase::Up => {
                if !self.held && !self.active {
                    return PointerOutcome::Ignored;
                }
                return self.cancel_active();
            }
            PointerPhase::Down | PointerPhase::Move => {
                let Some((px, py)) = sample.position else {
                    return if self.active || self.held {
                        self.cancel_active()
                    } else {
                        PointerOutcome::Ignored
                    };
                };
                if !self.active {
                    if self.held {
                        // Press began outside projected content, or contact was not
                        // established. Do not convert to touch until release.
                        return PointerOutcome::Ignored;
                    }
                    if sample.phase != PointerPhase::Down {
                        return PointerOutcome::Ignored;
                    }
                    let Some((x, y)) = viewport.map(px, py, false) else {
                        // Remember the held pointer so movement into the content area
                        // cannot create a touch.
                        self.held = true;
                        self.pointer_id = Some(sample.pointer_id);
                        return PointerOutcome::Ignored;
                    };
                    return self.emit_down(sample.pointer_id, x, y);
                }
                let Some((x, y)) = viewport.map(px, py, true) else {
                    return self.cancel_active();
                };
                self.emit_down(sample.pointer_id, x, y)
            }
        }
    }
}

/// Convenience adapter for minifb-style mouse polling.
///
/// `minifb` does not expose native touch pointers; this keeps the existing
/// mouse-as-touch behavior while routing through the same generation-safe state
/// machine used for native pointer injection.
pub fn apply_minifb_mouse(
    state: &mut SingleTouchInput,
    viewport: Viewport,
    generation: u64,
    session_active: bool,
    left_down: bool,
    position: Option<(f64, f64)>,
) -> PointerOutcome {
    let pointer_id = 0;
    let phase = if !left_down {
        PointerPhase::Up
    } else if state.is_active() {
        PointerPhase::Move
    } else {
        PointerPhase::Down
    };
    // minifb reports button state, not edge events; `apply` ignores redundant ups.
    state.apply(
        viewport,
        session_active,
        PointerSample::new(generation, pointer_id, phase, position),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewport() -> Viewport {
        Viewport {
            window_w: 1000,
            window_h: 1000,
            display_w: 800,
            display_h: 480,
        }
    }

    fn emit(outcome: PointerOutcome) -> [u8; 5] {
        match outcome {
            PointerOutcome::Emit(bytes) => bytes,
            PointerOutcome::Ignored => panic!("expected emit"),
        }
    }

    #[test]
    fn viewport_maps_letterbox_and_rejects_outside() {
        let v = viewport();
        assert_eq!(v.map(500.0, 500.0, false), Some((400, 240)));
        assert_eq!(v.map(500.0, 50.0, false), None);
        assert_eq!(v.map(500.0, 50.0, true), Some((400, 0)));
        assert_eq!(v.map(1200.0, 500.0, true), Some((800, 240)));
    }

    #[test]
    fn mouse_as_touch_press_move_release() {
        let mut s = SingleTouchInput::new(7);
        let v = viewport();
        assert_eq!(
            emit(apply_minifb_mouse(&mut s, v, 7, true, true, Some((500.0, 500.0)))),
            TouchScreenSingleReport::new(true, 400, 240).to_bytes()
        );
        assert_eq!(
            emit(apply_minifb_mouse(&mut s, v, 7, true, true, Some((1200.0, 500.0)))),
            TouchScreenSingleReport::new(true, 800, 240).to_bytes()
        );
        assert_eq!(
            emit(apply_minifb_mouse(&mut s, v, 7, true, false, None)),
            TouchScreenSingleReport::new(false, 800, 240).to_bytes()
        );
        assert_eq!(apply_minifb_mouse(&mut s, v, 7, true, false, None), PointerOutcome::Ignored);
    }

    #[test]
    fn outside_press_never_becomes_touch() {
        let mut s = SingleTouchInput::new(1);
        let v = viewport();
        assert_eq!(apply_minifb_mouse(&mut s, v, 1, true, true, Some((500.0, 50.0))), PointerOutcome::Ignored);
        assert_eq!(apply_minifb_mouse(&mut s, v, 1, true, true, Some((500.0, 500.0))), PointerOutcome::Ignored);
        assert_eq!(apply_minifb_mouse(&mut s, v, 1, true, false, None), PointerOutcome::Ignored);
        assert_eq!(
            emit(apply_minifb_mouse(&mut s, v, 1, true, true, Some((500.0, 500.0)))),
            TouchScreenSingleReport::new(true, 400, 240).to_bytes()
        );
    }

    #[test]
    fn generation_change_cancels_active_contact() {
        let mut s = SingleTouchInput::new(1);
        let v = viewport();
        emit(apply_minifb_mouse(&mut s, v, 1, true, true, Some((500.0, 500.0))));
        assert_eq!(
            emit(s.set_generation(2)),
            TouchScreenSingleReport::new(false, 400, 240).to_bytes()
        );
        assert_eq!(apply_minifb_mouse(&mut s, v, 1, true, true, Some((500.0, 500.0))), PointerOutcome::Ignored);
        assert_eq!(
            emit(apply_minifb_mouse(&mut s, v, 2, true, true, Some((500.0, 500.0)))),
            TouchScreenSingleReport::new(true, 400, 240).to_bytes()
        );
    }

    #[test]
    fn focus_loss_and_cancel_emit_release() {
        let mut s = SingleTouchInput::new(3);
        let v = viewport();
        emit(apply_minifb_mouse(&mut s, v, 3, true, true, Some((500.0, 500.0))));
        assert_eq!(
            emit(apply_minifb_mouse(&mut s, v, 3, false, true, Some((500.0, 500.0)))),
            TouchScreenSingleReport::new(false, 400, 240).to_bytes()
        );
        emit(apply_minifb_mouse(&mut s, v, 3, true, true, Some((500.0, 500.0))));
        assert_eq!(
            emit(s.apply(v, true, PointerSample::new(3, 0, PointerPhase::Cancel, None))),
            TouchScreenSingleReport::new(false, 400, 240).to_bytes()
        );
    }

    #[test]
    fn single_touch_ignores_secondary_pointer() {
        let mut s = SingleTouchInput::new(9);
        let v = viewport();
        emit(s.apply(v, true, PointerSample::new(9, 1, PointerPhase::Down, Some((500.0, 500.0)))));
        assert_eq!(
            s.apply(v, true, PointerSample::new(9, 2, PointerPhase::Down, Some((600.0, 500.0)))),
            PointerOutcome::Ignored
        );
        assert_eq!(
            s.apply(v, true, PointerSample::new(9, 2, PointerPhase::Up, Some((600.0, 500.0)))),
            PointerOutcome::Ignored
        );
        assert_eq!(
            emit(s.apply(v, true, PointerSample::new(9, 1, PointerPhase::Up, Some((500.0, 500.0))))),
            TouchScreenSingleReport::new(false, 400, 240).to_bytes()
        );
    }

    #[test]
    fn stale_generation_is_ignored() {
        let mut s = SingleTouchInput::new(5);
        let v = viewport();
        assert_eq!(
            s.apply(v, true, PointerSample::new(4, 0, PointerPhase::Down, Some((500.0, 500.0)))),
            PointerOutcome::Ignored
        );
    }
}
