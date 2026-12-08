//! Offline reference adapter from independent real Desktop receivers to the
//! split presentation policy. No transport, device or native window creation.
//! All adapter operations belong to one presentation thread. Each receiver
//! retains its own bounded protocol queue and codec state.
use crate::Desktop;
use catplay_desktop::{
    VideoCodec,
    input::Action,
    software::{DecodedFrame, H264Decoder},
    split::{Contact, Layout, Pane, Raster, Rect, Router, Session, Surface},
};
use catplay_hid::TouchScreenSingleReport;
use std::{sync::Arc, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Active {
    generation: u64,
    epoch: u64,
    display: (u16, u16),
}
fn active(source: &Desktop) -> Option<Active> {
    // One ownership snapshot, not independent check-then-read calls.
    let s = source.0.lock().unwrap();
    if !s.visible || !s.configured || s.screen.is_none() || s.session.is_none() {
        return None;
    }
    Some(Active {
        generation: s.video_generation?,
        epoch: s.ownership_epoch,
        display: (s.display.width, s.display.height),
    })
}
fn index(pane: Pane) -> usize {
    match pane {
        Pane::A => 0,
        Pane::B => 1,
    }
}

struct BoundFrame {
    session: Session,
    active: Active,
    decoded: DecodedFrame,
}
struct Slot {
    source: Desktop,
    decoder: H264Decoder,
    active: Option<Active>,
    frame: Option<BoundFrame>,
    pending: Option<(Instant, BoundFrame)>,
}

#[derive(Default)]
pub struct SplitBinding {
    slots: [Option<Slot>; 2],
    incarnation: [u64; 2],
    router: Router,
}
impl SplitBinding {
    /// The caller must be the sole video-queue consumer of each bound receiver.
    /// Do not bind a receiver simultaneously to the single-source presenter.
    pub fn bind(&mut self, pane: Pane, source: Desktop) -> Result<(), String> {
        let i = index(pane);
        // Desktop clones alias the same receiver. Compare the inner Arc,
        // not the address of the wrapper or a receiver-local numeric ID.
        if self.slots[1 - i]
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(&s.source.0, &source.0))
        {
            return Err("same receiver cannot occupy both panes".into());
        }
        let decoder = H264Decoder::new().map_err(|e| e.to_string())?;
        self.unbind(pane);
        self.slots[i] = Some(Slot {
            source,
            decoder,
            active: None,
            frame: None,
            pending: None,
        });
        Ok(())
    }
    pub fn unbind(&mut self, pane: Pane) {
        self.retire(pane);
        self.slots[index(pane)] = None;
    }
    fn retire(&mut self, pane: Pane) {
        // Release against the old bound receiver, never the new source.
        if let Some(release) = self.router.remove(pane) {
            self.dispatch(release);
        }
        if let Some(slot) = &mut self.slots[index(pane)] {
            slot.frame = None;
            slot.pending = None;
            slot.active = None;
        }
    }
    fn refresh(&mut self, pane: Pane) {
        let i = index(pane);
        if self.slots[i]
            .as_ref()
            .is_some_and(|s| s.active.is_some() && active(&s.source) != s.active)
        {
            self.retire(pane);
        }
    }
    fn refresh_all(&mut self) {
        self.refresh(Pane::A);
        self.refresh(Pane::B);
    }
    /// Consume at most one encoded access unit per pane per tick. A future
    /// deadline holds only that pane's single pending decoded frame; the peer
    /// is still serviced. This reference CPU decoder is synchronous, not the
    /// eventual production per-source worker scheduler.
    pub fn poll(&mut self, now: Instant) -> [Result<(), String>; 2] {
        [self.poll_pane(Pane::A, now), self.poll_pane(Pane::B, now)]
    }
    fn poll_pane(&mut self, pane: Pane, now: Instant) -> Result<(), String> {
        self.refresh(pane);
        let i = index(pane);
        let Some(slot) = &mut self.slots[i] else {
            return Ok(());
        };
        if let Some((deadline, _)) = &slot.pending {
            if *deadline > now {
                return Ok(());
            }
            let (_, frame) = slot.pending.take().unwrap();
            slot.frame = Some(frame);
            return Ok(());
        }
        let Some((deadline, packet)) = slot.source.pop_video() else {
            return Ok(());
        };
        let Some(current) = active(&slot.source) else {
            return Ok(());
        };
        if packet.generation != current.generation || packet.ownership_epoch != current.epoch {
            return Ok(());
        }
        if slot.active != Some(current) {
            self.retire(pane);
            let slot = self.slots[i].as_mut().unwrap();
            if let Err(error) = slot.decoder.reset() {
                slot.source.decoder_failed(packet.generation);
                return Err(error.to_string());
            }
            let incarnation = self.incarnation[i]
                .checked_add(1)
                .ok_or("pane incarnation exhausted")?;
            self.incarnation[i] = incarnation;
            slot.active = Some(current);
            // Surface is installed only once an actual decoded frame is due.
        }
        let slot = self.slots[i].as_mut().unwrap();
        let decoded = if packet.codec == VideoCodec::H264 {
            slot.decoder.decode(&packet).map_err(|e| e.to_string())
        } else {
            Err("offline split reference supports H.264 only".into())
        };
        let decoded = match decoded {
            Ok(Some(decoded)) => decoded,
            Ok(None) => return Ok(()),
            Err(error) => {
                slot.source.decoder_failed(packet.generation);
                self.retire(pane);
                return Err(error);
            }
        };
        if active(&slot.source) != Some(current) || decoded.generation != current.generation || decoded.ownership_epoch != current.epoch {
            self.retire(pane);
            return Ok(());
        }
        let session = Session {
            pane,
            incarnation: self.incarnation[i],
            generation: current.generation,
        };
        let frame = BoundFrame {
            session,
            active: current,
            decoded,
        };
        if deadline > now {
            slot.pending = Some((deadline, frame));
        } else {
            slot.frame = Some(frame);
        }
        Ok(())
    }
    // Activate only a due, current decoded frame. Never use stale input
    // geometry before a replacement frame has actually been decoded.
    fn prepare(&mut self) {
        self.refresh_all();
        for pane in [Pane::A, Pane::B] {
            let Some(frame) = self.slots[index(pane)]
                .as_ref()
                .and_then(|s| s.frame.as_ref())
            else {
                continue;
            };
            if self.router.current(frame.session) {
                continue;
            }
            let result = self.router.install(Surface {
                session: frame.session,
                display: frame.active.display,
            });
            debug_assert!(matches!(result, Ok(None)));
        }
    }
    pub fn session(&mut self, pane: Pane) -> Option<Session> {
        self.prepare();
        self.router.surface(pane).map(|s| s.session)
    }
    /// Compose bounded CPU raster; revalidate after composition and erase a
    /// pane if receiver ownership changed while sampling. Native submitters
    /// must revalidate again immediately before handing off their buffer.
    pub fn compose(&mut self, layout: Layout, width: u32, height: u32, out: &mut [u32]) -> bool {
        self.prepare();
        let frames = self.slots.each_ref().map(|s| {
            s.as_ref().and_then(|s| s.frame.as_ref()).map(|f| Raster {
                session: f.session,
                width: f.decoded.width,
                height: f.decoded.height,
                pixels: &f.decoded.pixels,
            })
        });
        if !self.router.compose(layout, width, height, frames, out) {
            return false;
        }
        self.refresh_all();
        for (pane, rect) in [Pane::A, Pane::B]
            .into_iter()
            .zip(layout.rects(width, height))
        {
            if self.router.surface(pane).is_none() {
                for y in rect.y..rect.y + rect.h {
                    let start = y as usize * width as usize + rect.x as usize;
                    out[start..start + rect.w as usize].fill(0);
                }
            }
        }
        true
    }
    fn dispatch(&self, contact: Contact) -> bool {
        let Some(slot) = &self.slots[index(contact.session.pane)] else {
            return false;
        };
        if !slot
            .frame
            .as_ref()
            .is_some_and(|f| f.session == contact.session && active(&slot.source) == Some(f.active))
        {
            return false;
        }
        let (x, y) = contact.point;
        slot.source.send_touch(
            contact.session.generation,
            TouchScreenSingleReport::new(contact.down, x, y).to_bytes(),
        )
    }
    /// Call only on a fresh physical down edge, never on an old held pointer
    /// after ownership loss or replacement. Input is serialized by the caller.
    pub fn begin(&mut self, pointer: u64, rects: [Rect; 2], x: f64, y: f64) -> Option<Contact> {
        self.prepare();
        let contact = self.router.begin(pointer, rects, x, y)?;
        if self.dispatch(contact) {
            Some(contact)
        } else {
            self.router.update(pointer, rects, None, false);
            self.router.focus_keyboard(None);
            None
        }
    }
    pub fn update(&mut self, pointer: u64, rects: [Rect; 2], pos: Option<(f64, f64)>, down: bool) -> Option<Contact> {
        self.prepare();
        let contact = self.router.update(pointer, rects, pos, down)?;
        if self.dispatch(contact) {
            Some(contact)
        } else {
            self.router.update(pointer, rects, None, false);
            None
        }
    }
    /// A queued keyboard action must carry the exact focus session it was
    /// created for; a late key cannot follow focus to another phone.
    pub fn keyboard(&mut self, session: Session, action: Action) -> bool {
        self.prepare();
        if self.router.keyboard() != Some(session) {
            return false;
        }
        self.slots[index(session.pane)].as_ref().is_some_and(|s| {
            s.frame
                .as_ref()
                .is_some_and(|f| f.session == session && active(&s.source) == Some(f.active))
                && s.source.send_control(session.generation, action)
        })
    }
}
impl Drop for SplitBinding {
    fn drop(&mut self) {
        self.unbind(Pane::A);
        self.unbind(Pane::B);
    }
}
