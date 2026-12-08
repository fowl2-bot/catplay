//! Explicit synthetic-only native preview. No settings, pairing, radio or
//! physical audio/mic access. Each source has a dedicated bounded worker.
use catplay_desktop::{
    input::Action,
    split::{Contact, Layout, Pane, Router, Session},
    split_preview::{PreviewFrame, Producer, surface, touch_report},
};
use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Latest {
    frame: Option<Arc<PreviewFrame>>,
    error: Option<String>,
}
struct Slot {
    session: Session,
    latest: Arc<Mutex<Latest>>,
    pause: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    inject_failure: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Slot {
    fn start(pane: Pane, incarnation: u64) -> Result<Self, Box<dyn Error>> {
        let surface = surface(pane, incarnation);
        let latest = Arc::new(Mutex::new(Latest::default()));
        let pause = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let inject_failure = Arc::new(AtomicBool::new(false));
        let (l, p, s, ack, fail) = (latest.clone(), pause.clone(), stop.clone(), paused.clone(), inject_failure.clone());
        let worker = thread::Builder::new()
            .name(format!("split-{pane:?}"))
            .spawn(move || {
                // Create codec on its owning thread. No shared decoder or queue.
                let result = (|| -> Result<(), String> {
                    let mut producer = Producer::new(surface).map_err(|e| e.to_string())?;
                    let period = Duration::from_millis(if pane == Pane::A { 33 } else { 50 });
                    while !s.load(Ordering::Relaxed) {
                        let start = Instant::now();
                        if fail.load(Ordering::Acquire) {
                            return Err("injected synthetic failure".into());
                        }
                        let is_paused = p.load(Ordering::Acquire);
                        ack.store(is_paused, Ordering::Release);
                        if !is_paused {
                            if let Some(frame) = producer.step()? {
                                l.lock().unwrap().frame = Some(Arc::new(frame));
                            }
                        }
                        thread::sleep(period.saturating_sub(start.elapsed()));
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    *l.lock().unwrap() = Latest {
                        frame: None,
                        error: Some(error),
                    };
                }
            })?;
        Ok(Self {
            session: surface.session,
            latest,
            pause,
            stop,
            paused,
            inject_failure,
            worker: Some(worker),
        })
    }
    fn snapshot(&self) -> Option<Arc<PreviewFrame>> {
        self.latest.lock().unwrap().frame.clone()
    }
    fn failed(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.is_finished())
    }
    fn toggle_pause(&self) {
        let old = self.pause.fetch_xor(true, Ordering::AcqRel);
        println!("{:?}: {}", self.session, if old { "resumed" } else { "stalled" });
    }
    fn send_touch(&self, contact: Contact) {
        if let Some(report) = touch_report(self.session, contact) {
            println!("{:?} touch {report:02x?}", self.session);
        }
    }
    fn send_key(&self, session: Session, action: Action) {
        if self.session == session {
            println!("{:?} HID {:?}", self.session, action.pulse());
        }
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Preview {
    slots: [Slot; 2],
    router: Router,
}
impl Preview {
    fn new() -> Result<Self, Box<dyn Error>> {
        let slots = [Slot::start(Pane::A, 1)?, Slot::start(Pane::B, 1)?];
        let mut router = Router::default();
        for slot in &slots {
            router.install(surface(slot.session.pane, slot.session.incarnation))?;
        }
        Ok(Self { slots, router })
    }
    fn send_touch(&self, contact: Contact) {
        for slot in &self.slots {
            slot.send_touch(contact);
        }
    }
    fn replace(&mut self, i: usize) -> Result<(), Box<dyn Error>> {
        let old = self.slots[i].session;
        let incarnation = old
            .incarnation
            .checked_add(1)
            .ok_or("incarnation exhausted")?;
        let replacement = Slot::start(old.pane, incarnation)?;
        if let Some(release) = self.router.install(surface(old.pane, incarnation))? {
            self.send_touch(release);
        }
        self.slots[i] = replacement;
        Ok(())
    }
    fn retire_failed(&mut self) {
        for slot in &self.slots {
            if slot.failed() && self.router.current(slot.session) {
                eprintln!("{:?} retired: {:?}", slot.session, slot.latest.lock().unwrap().error);
                // No live sink remains. Never deliver release to a replacement.
                self.router.remove(slot.session.pane);
            }
        }
    }
    fn compose(&self, layout: Layout, w: u32, h: u32, out: &mut [u32]) -> bool {
        let frames = self.slots.each_ref().map(Slot::snapshot);
        assert!(
            self.router
                .compose(layout, w, h, frames.each_ref().map(|f| f.as_ref().map(|f| f.raster())), out)
        );
        frames
            .iter()
            .all(|f| f.as_ref().is_some_and(|f| self.router.current(f.session)))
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
fn wait_for(mut ready: impl FnMut() -> bool) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if ready() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err("synthetic worker smoke timed out".into())
}
fn headless() -> Result<(), Box<dyn Error>> {
    let mut preview = Preview::new()?;
    wait_for(|| {
        preview
            .slots
            .iter()
            .all(|s| s.snapshot().is_some_and(|f| f.pts_us >= 66_666))
    })?;
    let mut out = vec![0; 320 * 200];
    assert!(preview.compose(Layout::SideBySide, 320, 200, &mut out));
    assert!(
        out.chunks_exact(320)
            .any(|r| r[..160].iter().any(|p| *p != 0))
    );
    assert!(
        out.chunks_exact(320)
            .any(|r| r[160..].iter().any(|p| *p != 0))
    );
    let a = preview.slots[0].snapshot().unwrap();
    let b = preview.slots[1].snapshot().unwrap();
    println!(
        "two independent H.264 workers: A {}x{} @ {}us, B {}x{} @ {}us",
        a.width, a.height, a.pts_us, b.width, b.height, b.pts_us
    );

    // Wait for the worker's pause acknowledgement, not a timing guess.
    preview.slots[0].toggle_pause();
    wait_for(|| preview.slots[0].paused.load(Ordering::Acquire))?;
    let held_a = preview.slots[0].snapshot().unwrap();
    let b_pts = preview.slots[1].snapshot().unwrap().pts_us;
    wait_for(|| {
        preview.slots[1]
            .snapshot()
            .is_some_and(|f| f.pts_us > b_pts)
    })?;
    assert!(Arc::ptr_eq(&held_a, &preview.slots[0].snapshot().unwrap()));

    // Inject failure into A only, including while paused. B keeps its exact
    // session and continues to advance. No live input device is involved.
    preview.slots[0]
        .inject_failure
        .store(true, Ordering::Release);
    wait_for(|| preview.slots[0].failed())?;
    preview.retire_failed();
    assert!(!preview.router.current(a.session));
    assert!(preview.router.current(b.session));
    let b_pts = preview.slots[1].snapshot().unwrap().pts_us;
    wait_for(|| {
        preview.slots[1]
            .snapshot()
            .is_some_and(|f| f.pts_us > b_pts)
    })?;
    assert!(!preview.compose(Layout::SideBySide, 320, 200, &mut out));
    assert!(
        out.chunks_exact(320)
            .all(|r| r[..160].iter().all(|p| *p == 0))
    );
    assert!(
        out.chunks_exact(320)
            .any(|r| r[160..].iter().any(|p| *p != 0))
    );
    preview.replace(0)?;
    wait_for(|| preview.slots[0].snapshot().is_some())?;
    let new_a = preview.slots[0].snapshot().unwrap();
    assert_ne!(new_a.session, a.session);
    assert!(preview.router.current(new_a.session));
    assert!(!preview.router.current(a.session));
    assert!(preview.router.current(b.session));
    assert!(preview.compose(Layout::Stacked, 320, 200, &mut out));
    println!("stall, isolated failure, replacement and stacked composition passed; no window/audio/radio");
    Ok(())
}
fn native(smoke: bool) -> Result<(), Box<dyn Error>> {
    let mut preview = Preview::new()?;
    let mut window = Window::new(
        "CatPlay synthetic split | Tab layout | 1/2 stall | F2/F3 replace | F4/F5 fail | Esc",
        960,
        540,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::Stretch,
            ..Default::default()
        },
    )?;
    window.set_target_fps(60);
    let start = Instant::now();
    let mut layout = Layout::SideBySide;
    let mut out = Vec::new();
    let mut held = true; // require a fresh down, including initial window activation
    let mut was_active = false;
    let mut prior_keys = Vec::new();
    let mut presented_both = false;
    while window.is_open() && (!smoke || start.elapsed() < Duration::from_secs(3)) {
        preview.retire_failed();
        let (w, h) = window.get_size();
        let valid = w > 0 && h > 0 && w <= 4096 && h <= 4096;
        let active = window.is_active() && valid;
        let down = window.get_mouse_down(MouseButton::Left);
        let pos = window
            .get_unscaled_mouse_pos(MouseMode::Pass)
            .map(|(x, y)| (f64::from(x), f64::from(y)));
        let keys = window.get_keys();
        let pressed: Vec<_> = keys
            .iter()
            .copied()
            .filter(|k| !prior_keys.contains(k))
            .collect();
        prior_keys = keys;
        let rects = layout.rects(w as u32, h as u32);
        let previous_focus = preview.router.keyboard();
        let mut local_change = false;
        if !active || !was_active {
            if let Some(release) = preview.router.update(1, rects, None, false) {
                preview.send_touch(release);
            }
            preview.router.focus_keyboard(None);
            held = down; // a still-held button must not migrate after reactivation
        } else {
            if pressed.contains(&Key::Escape) {
                break;
            }
            if pressed.contains(&Key::Tab) {
                if let Some(release) = preview.router.update(1, rects, None, false) {
                    preview.send_touch(release);
                }
                layout = if layout == Layout::SideBySide {
                    Layout::Stacked
                } else {
                    Layout::SideBySide
                };
                local_change = true;
            }
            if pressed.contains(&Key::Key1) {
                preview.slots[0].toggle_pause();
            }
            if pressed.contains(&Key::Key2) {
                preview.slots[1].toggle_pause();
            }
            if pressed.contains(&Key::F4) {
                preview.slots[0]
                    .inject_failure
                    .store(true, Ordering::Release);
            }
            if pressed.contains(&Key::F5) {
                preview.slots[1]
                    .inject_failure
                    .store(true, Ordering::Release);
            }
            if pressed.contains(&Key::F2) {
                preview.replace(0)?;
                local_change = true;
            }
            if pressed.contains(&Key::F3) {
                preview.replace(1)?;
                local_change = true;
            }
            if !local_change {
                let contact = if down && !held {
                    pos.and_then(|(x, y)| preview.router.begin(1, rects, x, y))
                } else {
                    preview.router.update(1, rects, pos, down)
                };
                if let Some(contact) = contact {
                    preview.send_touch(contact);
                }
                // Only fresh pulses, never a key held across a focus transition.
                if let Some(session) = preview
                    .router
                    .keyboard()
                    .filter(|s| Some(*s) == previous_focus)
                {
                    for key in pressed {
                        if let Some(action) = action(key) {
                            for slot in &preview.slots {
                                slot.send_key(session, action);
                            }
                        }
                    }
                }
            }
            held = down;
        }
        was_active = active;
        if valid {
            out.resize(w * h, 0);
            let both = preview.compose(layout, w as u32, h as u32, &mut out);
            window.update_with_buffer(&out, w, h)?;
            presented_both |= both;
        } else {
            window.update();
        }
    }
    if let Some(release) = preview.router.update(1, layout.rects(0, 0), None, false) {
        preview.send_touch(release);
    }
    if smoke && !presented_both {
        return Err("native smoke did not present both sources".into());
    }
    Ok(())
}
fn main() -> Result<(), Box<dyn Error>> {
    match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => native(false),
        [arg] if arg == "--headless" => headless(),
        [arg] if arg == "--smoke" => native(true),
        _ => Err("usage: catplay-split-preview [--headless | --smoke]".into()),
    }
}
