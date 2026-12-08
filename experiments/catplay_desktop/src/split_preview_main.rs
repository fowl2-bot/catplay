//! Explicit synthetic-only native preview. No settings, pairing, radio or
//! physical audio/mic access. Each source has a dedicated bounded worker.
use catplay_desktop::{
    input::Action,
    split::{Contact, Layout, Pane, Rect, Router, Session},
    split_preview::{PreviewFrame, Producer, surface, touch_report},
    split_window::{self, Backend},
};
use minifb::Key;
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
    fn compose_sessions(&self, layout: Layout, size: (u32, u32), out: &mut [u32]) -> [Option<Session>; 2] {
        let frames = self.slots.each_ref().map(Slot::snapshot);
        assert!(self.router.compose(
            layout,
            size.0,
            size.1,
            frames.each_ref().map(|f| f.as_ref().map(|f| f.raster())),
            out
        ));
        frames.each_ref().map(|f| {
            f.as_ref()
                .map(|f| f.session)
                .filter(|s| self.router.current(*s))
        })
    }
    fn compose_headless(&self, layout: Layout, w: u32, h: u32, out: &mut [u32]) -> bool {
        self.compose_sessions(layout, (w, h), out)
            .iter()
            .all(Option::is_some)
    }
}
impl Backend for Preview {
    fn poll(&mut self) {
        self.retire_failed();
    }
    fn compose(&mut self, layout: Layout, size: (u32, u32), out: &mut [u32]) -> [Option<Session>; 2] {
        self.compose_sessions(layout, size, out)
    }
    fn current(&mut self, session: Session) -> bool {
        self.retire_failed();
        self.router.current(session)
    }
    fn focus(&mut self) -> Option<Session> {
        self.router.keyboard()
    }
    fn begin(&mut self, expected: Session, rects: [Rect; 2], x: f64, y: f64) {
        if !self.router.current(expected) {
            return;
        }
        if let Some(contact) = self.router.begin(1, rects, x, y) {
            debug_assert_eq!(expected, contact.session);
            self.send_touch(contact);
        }
    }
    fn update(&mut self, rects: [Rect; 2], pos: Option<(f64, f64)>, down: bool) {
        if let Some(contact) = self.router.update(1, rects, pos, down) {
            self.send_touch(contact);
        }
    }
    fn cancel_input(&mut self) {
        self.update(Layout::SideBySide.rects(0, 0), None, false);
        self.router.focus_keyboard(None);
    }
    fn keyboard(&mut self, expected: Session, action: Action) {
        if self.router.keyboard() == Some(expected) {
            for slot in &self.slots {
                slot.send_key(expected, action);
            }
        }
    }
    fn local_key(&mut self, key: Key) -> Result<bool, Box<dyn Error>> {
        match key {
            Key::Key1 => self.slots[0].toggle_pause(),
            Key::Key2 => self.slots[1].toggle_pause(),
            Key::F4 => self.slots[0].inject_failure.store(true, Ordering::Release),
            Key::F5 => self.slots[1].inject_failure.store(true, Ordering::Release),
            Key::F2 => {
                self.replace(0)?;
                return Ok(true);
            }
            Key::F3 => {
                self.replace(1)?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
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
    assert!(preview.compose_headless(Layout::SideBySide, 320, 200, &mut out));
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
    assert!(!preview.compose_headless(Layout::SideBySide, 320, 200, &mut out));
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
    assert!(preview.compose_headless(Layout::Stacked, 320, 200, &mut out));
    println!("stall, isolated failure, replacement and stacked composition passed; no window/audio/radio");
    Ok(())
}
fn native(smoke: bool) -> Result<(), Box<dyn Error>> {
    split_window::run(
        &mut Preview::new()?,
        "CatPlay synthetic split | Tab layout | 1/2 stall | F2/F3 replace | F4/F5 fail | Esc",
        smoke,
    )
}
fn main() -> Result<(), Box<dyn Error>> {
    match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => native(false),
        [arg] if arg == "--headless" => headless(),
        [arg] if arg == "--smoke" => native(true),
        _ => Err("usage: catplay-split-preview [--headless | --smoke]".into()),
    }
}
