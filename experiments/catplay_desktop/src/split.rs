//! Offline two-pane routing policy. No transport or native device activation.
//! A pane is a stable source slot; an incarnation must never be reused.
use crate::Viewport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    A,
    B,
}
impl Pane {
    fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    SideBySide,
    Stacked,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}
impl Layout {
    pub fn rects(self, w: u32, h: u32) -> [Rect; 2] {
        match self {
            Self::SideBySide => [
                Rect { x: 0, y: 0, w: w / 2, h },
                Rect {
                    x: w / 2,
                    y: 0,
                    w: w - w / 2,
                    h,
                },
            ],
            Self::Stacked => [
                Rect { x: 0, y: 0, w, h: h / 2 },
                Rect {
                    x: 0,
                    y: h / 2,
                    w,
                    h: h - h / 2,
                },
            ],
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub pane: Pane,
    /// Monotonically increasing per pane, including source replacement.
    pub incarnation: u64,
    pub generation: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    pub session: Session,
    pub display: (u16, u16),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contact {
    pub session: Session,
    pub pointer: u64,
    pub point: (u16, u16),
    pub down: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Audio,
    Mic,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    pub session: Session,
    pub channel: Channel,
    revision: u64,
}

/// A single-threaded policy; a future native adapter must serialize grants
/// with device teardown/activation. A grant alone does not open any device.
#[derive(Default)]
pub struct Router {
    surfaces: [Option<Surface>; 2],
    newest: [u64; 2],
    contacts: [Option<Contact>; 2],
    keyboard: Option<Session>,
    audio: Option<Grant>,
    /// Opt-in second audio destination for purpose-aware mixing. Never implied
    /// by protocol ownership or the primary grant; cleared by any primary
    /// change so exclusive selection remains the safe default.
    shared_audio: Option<Grant>,
    mic: Option<Grant>,
    revision: u64,
}
impl Router {
    pub fn surface(&self, pane: Pane) -> Option<Surface> {
        self.surfaces[pane.index()]
    }
    pub fn current(&self, session: Session) -> bool {
        self.surface(session.pane)
            .is_some_and(|s| s.session == session)
    }
    /// Returns release for the old destination, never its replacement.
    /// Callers must dispatch before discarding the old source when possible.
    pub fn remove(&mut self, pane: Pane) -> Option<Contact> {
        let i = pane.index();
        self.surfaces[i] = None;
        if self.keyboard.is_some_and(|s| s.pane == pane) {
            self.keyboard = None;
        }
        if self.audio.is_some_and(|g| g.session.pane == pane) {
            self.audio = None;
        }
        if self.shared_audio.is_some_and(|g| g.session.pane == pane) {
            self.shared_audio = None;
        }
        if self.mic.is_some_and(|g| g.session.pane == pane) {
            self.mic = None;
        }
        self.contacts[i]
            .take()
            .map(|c| Contact { down: false, ..c })
    }
    /// Reject stale/reused incarnations without changing current state.
    pub fn install(&mut self, surface: Surface) -> Result<Option<Contact>, &'static str> {
        let i = surface.session.pane.index();
        if surface.session.incarnation <= self.newest[i] || surface.display.0 == 0 || surface.display.1 == 0 {
            return Err("invalid or reused surface incarnation");
        }
        let release = self.remove(surface.session.pane);
        self.newest[i] = surface.session.incarnation;
        self.surfaces[i] = Some(surface);
        Ok(release)
    }
    fn point(surface: Surface, rect: Rect, x: f64, y: f64, clamp: bool) -> Option<(u16, u16)> {
        Viewport::new((rect.w, rect.h), surface.display)
            .map(x - f64::from(rect.x), y - f64::from(rect.y), clamp)
    }
    /// At most one single-touch contact per pane; independent physical pointers
    /// can interact with both panes. Native multitouch reports are a later adapter.
    pub fn begin(&mut self, pointer: u64, rects: [Rect; 2], x: f64, y: f64) -> Option<Contact> {
        if self.contacts.iter().flatten().any(|c| c.pointer == pointer) {
            return None;
        }
        for pane in [Pane::A, Pane::B] {
            let i = pane.index();
            if self.contacts[i].is_some() {
                continue;
            }
            let Some(surface) = self.surfaces[i] else {
                continue;
            };
            let Some(point) = Self::point(surface, rects[i], x, y, false) else {
                continue;
            };
            let c = Contact {
                session: surface.session,
                pointer,
                point,
                down: true,
            };
            self.contacts[i] = Some(c);
            self.keyboard = Some(surface.session);
            return Some(c);
        }
        None
    }
    /// A held contact stays bound to its original pane even across the divider.
    pub fn update(&mut self, pointer: u64, rects: [Rect; 2], pos: Option<(f64, f64)>, down: bool) -> Option<Contact> {
        let i = self
            .contacts
            .iter()
            .position(|c| c.is_some_and(|c| c.pointer == pointer))?;
        let old = self.contacts[i]?;
        let surface = self.surfaces[i]?;
        let point = pos.and_then(|(x, y)| Self::point(surface, rects[i], x, y, true));
        // Invalid position (e.g. minimized window) cancels rather than retargets.
        let down = down && point.is_some();
        let c = Contact {
            point: point.unwrap_or(old.point),
            down,
            ..old
        };
        self.contacts[i] = down.then_some(c);
        (c != old).then_some(c)
    }
    /// Release all captured pointers without retiring a surface or changing
    /// explicit audio/microphone grants. The caller dispatches old releases.
    pub fn cancel_input(&mut self) -> [Option<Contact>; 2] {
        self.keyboard = None;
        self.contacts.each_mut().map(|contact| contact.take().map(|c| Contact { down: false, ..c }))
    }
    pub fn focus_keyboard(&mut self, session: Option<Session>) -> bool {
        if session.is_some_and(|s| !self.current(s)) {
            return false;
        }
        self.keyboard = session;
        true
    }
    pub fn keyboard(&self) -> Option<Session> {
        self.keyboard
    }
    pub fn grant(&mut self, channel: Channel, session: Option<Session>) -> Result<Option<Grant>, &'static str> {
        if session.is_some_and(|s| !self.current(s)) {
            return Err("stale focus target");
        }
        // No implicit grant from touch, keyboard focus, or reconnect.
        let revision = self
            .revision
            .checked_add(1)
            .ok_or("focus revision exhausted")?;
        self.revision = revision;
        let grant = session.map(|session| Grant {
            session,
            channel,
            revision,
        });
        match channel {
            Channel::Audio => {
                // A primary change revokes the opt-in share as well.
                self.audio = grant;
                self.shared_audio = None;
            }
            Channel::Mic => self.mic = grant,
        }
        Ok(grant)
    }
    /// Opt-in second audio destination, used only by purpose-aware mixing. The
    /// caller must have an explicit primary grant and must have collected
    /// independent consent for this destination. Returns a distinct grant.
    pub fn grant_shared_audio(&mut self, session: Option<Session>) -> Result<Option<Grant>, &'static str> {
        if session.is_some_and(|s| !self.current(s)) {
            return Err("stale shared focus target");
        }
        if session.is_some_and(|s| self.audio.is_some_and(|g| g.session == s)) {
            return Err("shared focus duplicates primary");
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or("focus revision exhausted")?;
        self.revision = revision;
        self.shared_audio = session.map(|session| Grant {
            session,
            channel: Channel::Audio,
            revision,
        });
        Ok(self.shared_audio)
    }
    pub fn shared_audio(&self) -> Option<Grant> {
        self.shared_audio
    }
    pub fn valid(&self, grant: Grant) -> bool {
        self.current(grant.session)
            && match grant.channel {
                Channel::Audio => self.audio == Some(grant) || self.shared_audio == Some(grant),
                Channel::Mic => self.mic == Some(grant),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn surface(pane: Pane, incarnation: u64, display: (u16, u16)) -> Surface {
        Surface {
            session: Session {
                pane,
                incarnation,
                generation: 7,
            },
            display,
        }
    }
    fn setup() -> (Router, Surface, Surface) {
        let mut r = Router::default();
        let a = surface(Pane::A, 1, (800, 480));
        let b = surface(Pane::B, 1, (400, 400));
        r.install(a).unwrap();
        r.install(b).unwrap();
        (r, a, b)
    }
    #[test]
    fn independent_geometry_and_contacts_with_equal_generations() {
        let (mut r, a, b) = setup();
        let rects = Layout::SideBySide.rects(1601, 480);
        assert_eq!(rects[0].w + rects[1].w, 1601);
        assert_eq!(r.begin(0, rects, 810., 240.), None); // B letterbox
        let first = r.begin(1, rects, 400., 240.).unwrap();
        let second = r.begin(2, rects, 1200.5, 240.).unwrap();
        assert_eq!((first.session, first.point), (a.session, (400, 240)));
        assert_eq!((second.session, second.point), (b.session, (200, 200)));
        assert_eq!(r.keyboard(), Some(b.session));
        let drag = r.update(1, rects, Some((1300., 240.)), true).unwrap();
        assert_eq!((drag.session, drag.point), (a.session, (800, 240)));
        assert_eq!(r.update(1, rects, None, false).unwrap().session, a.session);
        assert_eq!(r.update(2, rects, None, false).unwrap().session, b.session);
    }
    #[test]
    fn stacked_resize_invalid_position_and_duplicate_pointer() {
        let (mut r, a, b) = setup();
        let rects = Layout::Stacked.rects(800, 961);
        assert_eq!(rects[1].y, 480);
        assert_eq!(r.begin(1, rects, 400., 240.).unwrap().session, a.session);
        assert!(r.begin(1, rects, 400., 720.).is_none());
        assert_eq!(r.begin(2, rects, 400., 720.).unwrap().session, b.session);
        let release = r
            .update(2, Layout::Stacked.rects(0, 0), Some((0., 0.)), true)
            .unwrap();
        assert!(!release.down);
        assert_eq!(release.session, b.session);
        assert!(r.update(2, rects, Some((400., 240.)), true).is_none());
    }
    #[test]
    fn speaker_and_microphone_grants_are_independent() {
        let (mut r, a, _b) = setup();
        let speaker = r.grant(Channel::Audio, Some(a.session)).unwrap().unwrap();
        assert!(r.valid(speaker));
        let mic = r.grant(Channel::Mic, Some(a.session)).unwrap().unwrap();
        assert!(r.valid(speaker) && r.valid(mic));
        r.grant(Channel::Mic, None).unwrap();
        assert!(r.valid(speaker) && !r.valid(mic), "revoking mic revoked speaker");
        let mic = r.grant(Channel::Mic, Some(a.session)).unwrap().unwrap();
        r.grant(Channel::Audio, None).unwrap();
        assert!(!r.valid(speaker) && r.valid(mic), "revoking speaker revoked mic");
    }

    #[test]
    fn shared_audio_is_opt_in_distinct_and_revoked_with_primary() {
        let (mut r, a, b) = setup();
        let primary = r.grant(Channel::Audio, Some(a.session)).unwrap().unwrap();
        let shared = r.grant_shared_audio(Some(b.session)).unwrap().unwrap();
        assert_ne!(primary, shared);
        assert!(r.valid(primary) && r.valid(shared) && r.shared_audio() == Some(shared));
        // The same destination cannot be both primary and shared.
        assert!(r.grant_shared_audio(Some(a.session)).is_err());
        // A primary change revokes the share; it is never implied.
        let moved = r.grant(Channel::Audio, Some(b.session)).unwrap().unwrap();
        assert!(!r.valid(primary) && !r.valid(shared) && r.valid(moved));
        assert_eq!(r.shared_audio(), None);
        let shared = r.grant_shared_audio(Some(a.session)).unwrap().unwrap();
        // Removing either pane clears every grant on that pane.
        r.remove(Pane::A);
        assert!(!r.valid(shared) && r.valid(moved));
        assert_eq!(r.shared_audio(), None);
        // Mic grants stay independent of audio shares.
        let mic = r.grant(Channel::Mic, Some(b.session)).unwrap().unwrap();
        let shared = r.grant_shared_audio(Some(a.session));
        assert!(shared.is_err(), "stale shared target after remove");
        r.install(surface(Pane::A, 2, (800, 480))).unwrap();
        let a2 = r.surface(Pane::A).unwrap().session;
        let shared = r.grant_shared_audio(Some(a2)).unwrap().unwrap();
        assert!(r.valid(mic) && r.valid(shared));
        r.grant(Channel::Mic, None).unwrap();
        assert!(r.valid(shared) && !r.valid(mic));
    }

    #[test]
    fn focus_switch_and_reconnect_fail_closed() {
        let (mut r, a, b) = setup();
        let rects = Layout::SideBySide.rects(1600, 480);
        r.begin(1, rects, 400., 240.).unwrap();
        let audio = r.grant(Channel::Audio, Some(a.session)).unwrap().unwrap();
        let mic = r.grant(Channel::Mic, Some(b.session)).unwrap().unwrap();
        r.focus_keyboard(Some(b.session));
        assert!(r.valid(audio) && r.valid(mic));
        let audio_b = r.grant(Channel::Audio, Some(b.session)).unwrap().unwrap();
        let audio_a = r.grant(Channel::Audio, Some(a.session)).unwrap().unwrap();
        assert!(!r.valid(audio) && !r.valid(audio_b) && r.valid(audio_a));
        let new_a = surface(Pane::A, 2, (800, 480));
        let release = r.install(new_a).unwrap().unwrap();
        assert_eq!(release.session, a.session);
        assert!(!release.down && !r.valid(audio_a) && r.valid(mic));
        assert_eq!(r.keyboard(), Some(b.session));
        assert!(r.install(a).is_err());
        assert!(r.grant(Channel::Mic, Some(a.session)).is_err());
        assert!(!r.focus_keyboard(Some(a.session)));
        assert!(r.update(1, rects, Some((400., 240.)), true).is_none());
        r.remove(Pane::B);
        assert!(!r.valid(mic));
        assert_eq!(r.keyboard(), None);
    }
}

/// Decoded synthetic frame, tagged before it reaches the compositor.
/// Raster dimensions may differ from negotiated HID dimensions.
pub struct Raster<'a> {
    pub session: Session,
    pub width: usize,
    pub height: usize,
    pub pixels: &'a [u32],
}

impl Router {
    /// CPU reference compositor for offline tests and synthetic preview only.
    /// No changes to the existing GPU or single-source presentation path.
    /// Black bars, absent and stale sources remain black on every frame.
    pub fn compose(&self, layout: Layout, width: u32, height: u32, frames: [Option<Raster<'_>>; 2], out: &mut [u32]) -> bool {
        let (w, h) = (width as usize, height as usize);
        if w.checked_mul(h) != Some(out.len()) {
            return false;
        }
        out.fill(0);
        for (slot, (rect, frame)) in layout
            .rects(width, height)
            .into_iter()
            .zip(frames)
            .enumerate()
        {
            let Some(frame) = frame else {
                continue;
            };
            // Enforce position as well as identity; a source cannot jump panes.
            if slot != frame.session.pane.index()
                || !self.current(frame.session)
                || frame.width == 0
                || frame.height == 0
                || frame.width.checked_mul(frame.height) != Some(frame.pixels.len())
                || rect.w == 0
                || rect.h == 0
            {
                continue;
            }
            let display = self.surface(frame.session.pane).unwrap().display;
            let (dw, dh) = (f64::from(display.0), f64::from(display.1));
            let (rw, rh) = (f64::from(rect.w), f64::from(rect.h));
            let scale = (rw / dw).min(rh / dh);
            let (fw, fh) = (dw * scale, dh * scale);
            for y in 0..rect.h {
                let v = (f64::from(y) + 0.5 - (rh - fh) / 2.) / fh;
                if !(0. ..1.).contains(&v) {
                    continue;
                }
                let sy = ((v * frame.height as f64) as usize).min(frame.height - 1);
                for x in 0..rect.w {
                    let u = (f64::from(x) + 0.5 - (rw - fw) / 2.) / fw;
                    if !(0. ..1.).contains(&u) {
                        continue;
                    }
                    let sx = ((u * frame.width as f64) as usize).min(frame.width - 1);
                    out[(rect.y + y) as usize * w + (rect.x + x) as usize] = frame.pixels[sy * frame.width + sx];
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod composition_tests {
    use super::*;
    #[test]
    fn two_synthetic_rasters_and_stale_frame_isolation() {
        let mut r = Router::default();
        let a = Session {
            pane: Pane::A,
            incarnation: 1,
            generation: 7,
        };
        let b = Session {
            pane: Pane::B,
            incarnation: 1,
            generation: 7,
        };
        r.install(Surface {
            session: a,
            display: (800, 480),
        })
        .unwrap();
        r.install(Surface {
            session: b,
            display: (400, 400),
        })
        .unwrap();
        let mut out = [0; 16 * 6];
        let ra = [0xff0000; 4];
        let rb = [0x0000ff; 9];
        let a_frame = || Raster {
            session: a,
            width: 2,
            height: 2,
            pixels: &ra,
        };
        let b_frame = || Raster {
            session: b,
            width: 3,
            height: 3,
            pixels: &rb,
        };
        assert!(r.compose(Layout::SideBySide, 16, 6, [Some(a_frame()), Some(b_frame())], &mut out));
        assert_eq!(out[3 * 16 + 4], 0xff0000);
        assert_eq!(out[3 * 16 + 12], 0x0000ff);
        assert_eq!(out[3 * 16 + 8], 0); // B side bar
        assert_eq!(out[4], 0); // A top bar
        r.install(Surface {
            session: Session { incarnation: 2, ..a },
            display: (800, 480),
        })
        .unwrap();
        assert!(r.compose(Layout::SideBySide, 16, 6, [Some(a_frame()), Some(b_frame())], &mut out));
        assert_eq!(out[3 * 16 + 4], 0);
        assert_eq!(out[3 * 16 + 12], 0x0000ff);
        assert!(r.compose(Layout::SideBySide, 16, 6, [Some(b_frame()), None], &mut out));
        assert!(out.iter().all(|p| *p == 0));
    }
}
