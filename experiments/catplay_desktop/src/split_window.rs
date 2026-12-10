//! Shared native split window driver. The backend owns receiver state,
//! geometry, routing and protocol input; the window owns physical edges.
use crate::{
    input::Action,
    split::{Layout, Rect, Session},
};
use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use std::{
    error::Error,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Sessions = [Option<Session>; 2];
type Size = (u32, u32);

pub trait Backend {
    fn poll(&mut self);
    /// Return exactly the sessions represented by nonblank submitted rasters.
    fn compose(&mut self, layout: Layout, size: Size, pixels: &mut [u32]) -> Sessions;
    /// Recheck the actual owner of each rendered session just before submit.
    fn current(&mut self, session: Session) -> bool;
    fn focus(&mut self) -> Option<Session>;
    /// Only the specified previously rendered session may receive a new down.
    fn begin(&mut self, expected: Session, rects: [Rect; 2], x: f64, y: f64);
    fn update(&mut self, rects: [Rect; 2], pos: Option<(f64, f64)>, down: bool);
    fn cancel_input(&mut self);
    /// Terminal presenter cleanup, including window-creation failure.
    /// Unlike transient input cancellation, this may revoke capture grants.
    fn finish(&mut self) {
        self.cancel_input();
    }
    fn keyboard(&mut self, expected: Session, action: Action);
    /// Optional backend-specific keys (e.g. synthetic fault injection).
    /// True means the displayed geometry/session may have changed.
    fn local_key(&mut self, _key: Key) -> Result<bool> {
        Ok(false)
    }
}

fn action(key: Key) -> Option<Action> {
    Some(match key {
        Key::Left => Action::Move(-127, 0),
        Key::Right => Action::Move(127, 0),
        Key::Up => Action::Move(0, -127),
        Key::Down => Action::Move(0, 127),
        Key::Enter => Action::Select,
        Key::Home => Action::Home,
        Key::Backspace => Action::Back,
        _ => return None,
    })
}
fn target(sessions: Sessions, rects: [Rect; 2], x: f64, y: f64) -> Option<Session> {
    // Pane bounds only: the backend's Router applies letterbox/HID mapping.
    rects.iter().zip(sessions).find_map(|(r, s)| {
        (x >= f64::from(r.x) && x < f64::from(r.x + r.w) && y >= f64::from(r.y) && y < f64::from(r.y + r.h))
            .then_some(s)
            .flatten()
    })
}
#[derive(Default)]
struct Edges {
    was_active: bool,
    held: bool,
    keys: Vec<Key>,
    geometry: Option<(Layout, Size)>,
}
struct Sample {
    cancel: bool,
    down_edge: bool,
    pressed: Vec<Key>,
}
impl Edges {
    fn sample(&mut self, active: bool, down: bool, keys: Vec<Key>, geometry: (Layout, Size)) -> Sample {
        let cancel = !active || !self.was_active || self.geometry != Some(geometry);
        let pressed = if cancel {
            vec![]
        } else {
            keys.iter()
                .copied()
                .filter(|k| !self.keys.contains(k))
                .collect()
        };
        let down_edge = !cancel && down && !self.held;
        self.was_active = active;
        self.held = down;
        self.keys = keys;
        self.geometry = Some(geometry);
        Sample {
            cancel,
            down_edge,
            pressed,
        }
    }
}
fn erase(rect: Rect, size: Size, pixels: &mut [u32]) {
    for y in rect.y..rect.y + rect.h {
        let start = y as usize * size.0 as usize + rect.x as usize;
        pixels[start..start + rect.w as usize].fill(0);
    }
}

/// Must run on the native UI thread. No audio, capture, transport or settings.
/// If smoke=true, require both panes to have been submitted in one frame.
pub fn run(backend: &mut impl Backend, title: &str, smoke: bool) -> Result<()> {
    with_finish(backend, |backend| {
        let mut window = Window::new(
            title,
            960,
            540,
            WindowOptions {
                resize: true,
                scale_mode: ScaleMode::Stretch,
                ..Default::default()
            },
        )?;
        window.set_target_fps(60);
        run_loop(backend, &mut window, smoke)
    })
}

/// Every return path is terminal: release input and any backend capture
/// grants even when window creation failed or the caller retains the backend.
fn with_finish<B: Backend>(backend: &mut B, operation: impl FnOnce(&mut B) -> Result<()>) -> Result<()> {
    let result = operation(backend);
    backend.finish();
    result
}
fn run_loop(backend: &mut impl Backend, window: &mut Window, smoke: bool) -> Result<()> {
    let start = Instant::now();
    let mut layout = Layout::SideBySide;
    let mut out = Vec::new();
    let mut edges = Edges::default();
    let mut displayed = [None; 2];
    let mut presented_both = false;
    while window.is_open() && (!smoke || start.elapsed() < Duration::from_secs(3)) {
        backend.poll();
        let (w, h) = window.get_size();
        let valid = w > 0 && h > 0 && w <= 4096 && h <= 4096;
        let size = if valid { (w as u32, h as u32) } else { (0, 0) };
        let active = window.is_active() && valid;
        let down = window.get_mouse_down(MouseButton::Left);
        let pos = window
            .get_unscaled_mouse_pos(MouseMode::Pass)
            .map(|(x, y)| (f64::from(x), f64::from(y)));
        let sample = edges.sample(active, down, window.get_keys(), (layout, size));
        let rects = layout.rects(size.0, size.1);
        let prior_focus = backend.focus();
        if sample.cancel {
            backend.cancel_input();
        } else {
            if sample.pressed.contains(&Key::Escape) {
                break;
            }
            let mut changed = false;
            if sample.pressed.contains(&Key::Tab) {
                layout = if layout == Layout::SideBySide {
                    Layout::Stacked
                } else {
                    Layout::SideBySide
                };
                changed = true;
                // We've consumed this geometry transition; do not discard the
                // freshly rendered new layout again next tick.
                edges.geometry = Some((layout, size));
            }
            for key in &sample.pressed {
                changed |= backend.local_key(*key)?;
            }
            if changed {
                backend.cancel_input();
            } else {
                if sample.down_edge {
                    if let Some((x, y)) = pos {
                        if let Some(expected) = target(displayed, rects, x, y).filter(|s| backend.current(*s)) {
                            backend.begin(expected, rects, x, y);
                        }
                    }
                } else {
                    backend.update(rects, pos, down);
                }
                if let Some(focus) = backend
                    .focus()
                    .filter(|s| Some(*s) == prior_focus && displayed.contains(&Some(*s)) && backend.current(*s))
                {
                    for key in &sample.pressed {
                        if let Some(a) = action(*key) {
                            backend.keyboard(focus, a);
                        }
                    }
                }
            }
        }
        if valid {
            out.resize(w * h, 0);
            let mut submitted = backend.compose(layout, size, &mut out);
            for (session, rect) in submitted.iter_mut().zip(layout.rects(size.0, size.1)) {
                if session.is_some_and(|s| !backend.current(s)) {
                    erase(rect, size, &mut out);
                    *session = None;
                }
            }
            window.update_with_buffer(&out, w, h)?;
            displayed = submitted;
            presented_both |= submitted.iter().all(Option::is_some);
        } else {
            displayed = [None; 2];
            window.update();
        }
    }
    if smoke && !presented_both {
        return Err("native smoke did not present both sources".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split::Pane;
    #[derive(Default)]
    struct FinishProbe {
        cancels: usize,
        finishes: usize,
    }
    impl Backend for FinishProbe {
        fn poll(&mut self) {}
        fn compose(&mut self, _: Layout, _: Size, _: &mut [u32]) -> Sessions {
            [None; 2]
        }
        fn current(&mut self, _: Session) -> bool {
            false
        }
        fn focus(&mut self) -> Option<Session> {
            None
        }
        fn begin(&mut self, _: Session, _: [Rect; 2], _: f64, _: f64) {}
        fn update(&mut self, _: [Rect; 2], _: Option<(f64, f64)>, _: bool) {}
        fn cancel_input(&mut self) {
            self.cancels += 1;
        }
        fn finish(&mut self) {
            self.finishes += 1;
            self.cancel_input();
        }
        fn keyboard(&mut self, _: Session, _: Action) {}
    }
    #[test]
    fn terminal_cleanup_runs_once_for_success_and_early_error() {
        let mut probe = FinishProbe::default();
        with_finish(&mut probe, |backend| {
            backend.cancel_input();
            assert_eq!(backend.finishes, 0);
            Ok(())
        })
        .unwrap();
        assert_eq!((probe.finishes, probe.cancels), (1, 2));
        let error = with_finish(&mut probe, |_| Err("window creation failed".into())).unwrap_err();
        assert_eq!(error.to_string(), "window creation failed");
        assert_eq!((probe.finishes, probe.cancels), (2, 3));
    }
    #[test]
    fn focus_resize_layout_and_held_edges() {
        let mut e = Edges::default();
        let size = (800, 480);
        let g = (Layout::SideBySide, size);
        let key = Key::Enter;
        let s = e.sample(true, true, vec![key], g);
        assert!(s.cancel && !s.down_edge && s.pressed.is_empty());
        let s = e.sample(true, true, vec![key], g);
        assert!(!s.cancel && !s.down_edge && s.pressed.is_empty());
        e.sample(true, false, vec![], g);
        let s = e.sample(true, true, vec![key], g);
        assert!(!s.cancel && s.down_edge && s.pressed == vec![key]);
        let resized = (Layout::SideBySide, (801, 480));
        assert!(e.sample(true, true, vec![key], resized).cancel);
        let s = e.sample(true, true, vec![key], resized);
        assert!(!s.down_edge && s.pressed.is_empty());
        assert!(e.sample(false, true, vec![key], resized).cancel);
        assert!(e.sample(true, true, vec![key], resized).cancel);
        assert!(
            e.sample(true, true, vec![key], (Layout::Stacked, size))
                .cancel
        );
    }
    #[test]
    fn only_displayed_session_is_a_target() {
        let a = Session {
            pane: Pane::A,
            incarnation: 1,
            generation: 7,
        };
        let replacement = Session { incarnation: 2, ..a };
        let b = Session { pane: Pane::B, ..a };
        let rects = Layout::SideBySide.rects(801, 480);
        assert_eq!(target([Some(a), Some(b)], rects, 399., 240.), Some(a));
        assert_eq!(target([Some(a), Some(b)], rects, 400., 240.), Some(b));
        assert_eq!(target([None, Some(b)], rects, 399., 240.), None);
        assert_ne!(target([Some(a), Some(b)], rects, 399., 240.), Some(replacement));
        assert_eq!(target([Some(a), Some(b)], rects, f64::NAN, 240.), None);
    }
}
