//! Offline reference adapter from independent real Desktop receivers to the
//! split presentation policy. No transport, device or native window creation.
//! All adapter operations belong to one presentation thread. Each receiver
//! retains its own bounded protocol queue and codec state.
use crate::{
    Desktop,
    split_decode::{CpuRaster, Job, Lane},
};
use catplay_desktop::{
    input::Action,
    split::{Channel, Contact, Grant, Layout, Pane, Raster, Rect, Router, Session, Surface},
    split_window::{self, Backend},
};
use catplay_hid::TouchScreenSingleReport;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

// Session tags may outlive a presenter, so never restart incarnation IDs
// at one when a receiver is moved to another binding.
static NEXT_INCARNATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Active {
    pub generation: u64,
    pub epoch: u64,
    pub display: (u16, u16),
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
    decoded: CpuRaster,
}
struct Slot {
    source: Desktop,
    active: Option<Active>,
    frame: Option<BoundFrame>,
    pending: Option<(Instant, BoundFrame)>,
}

#[derive(Default)]
pub struct SplitBinding {
    slots: [Option<Slot>; 2],
    lanes: [Option<Lane>; 2],
    incarnation: [u64; 2],
    router: Router,
    reported_errors: [Option<String>; 2],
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
        let same = self.slots[i]
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(&s.source.0, &source.0));
        if same {
            // Rebinding the same live source is idempotent. Restart a dead
            // decode lane in place without relinquishing its receiver claim.
            if self.lanes[i].as_ref().is_none_or(Lane::finished) {
                self.lanes[i] = Some(Lane::new()?);
                self.retire(pane);
            }
            return Ok(());
        }
        if self.lanes[i].as_ref().is_none_or(Lane::finished) {
            self.lanes[i] = Some(Lane::new()?);
        }
        {
            // Claim under the same receiver lock used by recorder setup.
            // Reject another binding without touching its lease or our old slot.
            let mut state = source.0.lock().unwrap();
            if matches!(state.split_mic_focus, crate::SplitMicFocus::Bound(_))
                || matches!(state.split_audio_focus, crate::SplitAudioFocus::Bound(_))
            {
                return Err("receiver already claimed by a split binding".into());
            }
            state.revoke_microphone();
            state.revoke_split_audio_focus();
            state.split_mic_focus = crate::SplitMicFocus::Bound(None);
            state.split_audio_focus = crate::SplitAudioFocus::Bound(None);
            // Bound(None) denies capture/output until an explicit grant, even
            // when the previous focus was Unmanaged (which allowed both).
            state.purge_speaker_output();
        }
        self.unbind(pane);
        self.reported_errors[i] = None;
        self.slots[i] = Some(Slot {
            source,
            active: None,
            frame: None,
            pending: None,
        });
        Ok(())
    }
    pub fn unbind(&mut self, pane: Pane) {
        self.retire(pane);
        if let Some(slot) = self.slots[index(pane)].take() {
            // Do not re-enable unmanaged capture or speaker output after
            // releasing the claim.
            let mut s = slot.source.0.lock().unwrap();
            s.revoke_split_audio_focus();
            s.split_mic_focus = crate::SplitMicFocus::Detached;
            s.split_audio_focus = crate::SplitAudioFocus::Detached;
        }
    }
    fn retire(&mut self, pane: Pane) {
        // Release against the old bound receiver, never the new source.
        if let Some(release) = self.router.remove(pane) {
            self.dispatch(release);
        }
        if let Some(slot) = &mut self.slots[index(pane)] {
            let mut s = slot.source.0.lock().unwrap();
            s.revoke_split_mic_focus();
            s.revoke_split_audio_focus();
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
    /// True while an encoded access unit is outstanding in this pane's lane.
    /// A retired or replaced receiver cannot spawn a second worker to escape
    /// a stalled codec; the old result must drain first.
    pub fn decoding(&self, pane: Pane) -> bool {
        self.lanes[index(pane)].as_ref().is_some_and(Lane::busy)
    }
    /// Nonblocking with respect to decode work: one outstanding job per pane,
    /// no shared codec, and one pending future raster per pane. Receiver state
    /// snapshots and queue pops still use the existing short receiver lock.
    pub fn poll(&mut self, now: Instant) -> [Result<(), String>; 2] {
        [self.poll_pane(Pane::A, now), self.poll_pane(Pane::B, now)]
    }
    fn poll_pane(&mut self, pane: Pane, now: Instant) -> Result<(), String> {
        self.refresh(pane);
        let i = index(pane);
        let Some(lane) = &mut self.lanes[i] else {
            return Ok(());
        };
        match lane.take() {
            Ok(Some(done)) => {
                let current = self.slots[i].as_ref().is_some_and(|slot| {
                    slot.active == Some(done.active)
                        && active(&slot.source) == Some(done.active)
                        && done.session.incarnation == self.incarnation[i]
                });
                if current {
                    let slot = self.slots[i].as_mut().unwrap();
                    match done.result {
                        Ok(Some(decoded)) => {
                            let frame = BoundFrame {
                                session: done.session,
                                active: done.active,
                                decoded,
                            };
                            if done.deadline > now {
                                slot.pending = Some((done.deadline, frame));
                            } else {
                                slot.frame = Some(frame);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            slot.source.decoder_failed(done.session.generation);
                            self.retire(pane);
                            return Err(error);
                        }
                    }
                    return Ok(());
                }
                // Stale completion: never notify or invalidate replacement.
            }
            Ok(None) => {}
            Err(error) => {
                if self.slots[i].is_none() {
                    return Ok(());
                }
                self.retire(pane);
                return Err(error);
            }
        }
        if self.lanes[i].as_ref().unwrap().busy() {
            return Ok(());
        }
        let Some(slot) = &mut self.slots[i] else {
            return Ok(());
        };
        if let Some((deadline, _)) = &slot.pending {
            if *deadline <= now {
                let (_, frame) = slot.pending.take().unwrap();
                slot.frame = Some(frame);
            }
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
            self.incarnation[i] = NEXT_INCARNATION
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| "pane incarnation exhausted")?;
            self.slots[i].as_mut().unwrap().active = Some(current);
        }
        let session = Session {
            pane,
            incarnation: self.incarnation[i],
            generation: current.generation,
        };
        if let Err(error) = self.lanes[i].as_mut().unwrap().submit(Job {
            session,
            active: current,
            deadline,
            packet,
        }) {
            self.slots[i]
                .as_ref()
                .unwrap()
                .source
                .decoder_failed(current.generation);
            self.retire(pane);
            return Err(error);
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
    /// Explicitly switch speaker output focus. Revocation of every old speaker
    /// grant is synchronous and precedes any new authorization. This never
    /// changes receiver protocol main/alt audio visibility, pairing, or
    /// microphone focus. At most one speaker grant exists (exclusive default).
    pub fn grant_speaker(&mut self, target: Option<Session>) -> Result<Option<Grant>, &'static str> {
        self.prepare();
        if target.is_some_and(|s| !self.router.current(s)) {
            return Err("stale speaker focus target");
        }
        for slot in self.slots.iter().flatten() {
            slot.source.0.lock().unwrap().revoke_split_audio_focus();
        }
        let grant = self.router.grant(Channel::Audio, target)?;
        let Some(grant) = grant else {
            return Ok(None);
        };
        let accepted = self.slots[index(grant.session.pane)]
            .as_ref()
            .is_some_and(|slot| {
                let Some(frame) = slot.frame.as_ref().filter(|f| f.session == grant.session) else {
                    return false;
                };
                let mut s = slot.source.0.lock().unwrap();
                if !s.visible
                    || !s.configured
                    || s.screen.is_none()
                    || s.session.is_none()
                    || s.video_generation != Some(frame.active.generation)
                    || s.ownership_epoch != frame.active.epoch
                {
                    return false;
                }
                let bound = s.bind_split_audio_grant(grant);
                if !bound {
                    s.revoke_split_audio_focus();
                }
                bound
            });
        if !accepted {
            let _ = self.router.grant(Channel::Audio, None);
            return Err("speaker focus target unavailable");
        }
        Ok(Some(grant))
    }

    pub fn speaker_grant_valid(&mut self, grant: Grant) -> bool {
        self.prepare();
        grant.channel == Channel::Audio
            && self.router.valid(grant)
            && self.slots[index(grant.session.pane)]
                .as_ref()
                .is_some_and(|slot| {
                    let s = slot.source.0.lock().unwrap();
                    matches!(&s.split_audio_focus, crate::SplitAudioFocus::Bound(Some(current)) if *current == grant)
                        && s.speaker_output_allowed()
                })
    }
    /// Explicitly switch capture focus. Revocation of every old lease is
    /// synchronous and precedes any new authorization. Neither touch nor
    /// keyboard input can grant microphone access. The phone must open a
    /// fresh recorder under its existing duplex negotiation.
    pub fn grant_microphone(&mut self, target: Option<Session>) -> Result<Option<Grant>, &'static str> {
        self.prepare();
        if target.is_some_and(|s| !self.router.current(s)) {
            return Err("stale microphone focus target");
        }
        for slot in self.slots.iter().flatten() {
            slot.source.0.lock().unwrap().revoke_split_mic_focus();
        }
        let grant = self.router.grant(Channel::Mic, target)?;
        let Some(grant) = grant else {
            return Ok(None);
        };
        let accepted = self.slots[index(grant.session.pane)]
            .as_ref()
            .is_some_and(|slot| {
                let Some(frame) = slot.frame.as_ref().filter(|f| f.session == grant.session) else {
                    return false;
                };
                let mut s = slot.source.0.lock().unwrap();
                if !matches!(s.split_mic_focus, crate::SplitMicFocus::Bound(_))
                    || s.microphone_factory.is_none()
                    || s.microphone_reconnect_required
                    || !s.visible
                    || !s.configured
                    || s.screen.is_none()
                    || s.session.is_none()
                    || s.video_generation != Some(frame.active.generation)
                    || s.ownership_epoch != frame.active.epoch
                {
                    return false;
                }
                s.split_mic_focus = crate::SplitMicFocus::Bound(Some(grant));
                true
            });
        if !accepted {
            let _ = self.router.grant(Channel::Mic, None);
            return Err("microphone focus target unavailable or not consented");
        }
        Ok(Some(grant))
    }

    pub fn microphone_grant_valid(&mut self, grant: Grant) -> bool {
        self.prepare();
        grant.channel == Channel::Mic
            && self.router.valid(grant)
            && self.slots[index(grant.session.pane)]
                .as_ref()
                .is_some_and(|slot| {
                    let s = slot.source.0.lock().unwrap();
                    matches!(&s.split_mic_focus,crate::SplitMicFocus::Bound(Some(current)) if *current == grant)
                        && s.microphone_focus_allows_capture()
                        && s.microphone_factory.is_some()
                        && !s.microphone_reconnect_required
                })
    }

    /// Compose bounded CPU raster; revalidate after composition and erase a
    /// pane if receiver ownership changed while sampling. Return the exact
    /// session tags associated with this buffer, never a later observation.
    pub fn compose_sessions(&mut self, layout: Layout, width: u32, height: u32, out: &mut [u32]) -> Option<[Option<Session>; 2]> {
        self.prepare();
        let frames = self.slots.each_ref().map(|s| {
            s.as_ref().and_then(|s| s.frame.as_ref()).map(|f| Raster {
                session: f.session,
                width: f.decoded.width,
                height: f.decoded.height,
                pixels: &f.decoded.pixels,
            })
        });
        let mut submitted = frames.each_ref().map(|f| {
            f.as_ref()
                .map(|f| f.session)
                .filter(|s| self.router.current(*s))
        });
        if !self.router.compose(layout, width, height, frames, out) {
            return None;
        }
        self.refresh_all();
        for (session, rect) in submitted.iter_mut().zip(layout.rects(width, height)) {
            if session.is_none_or(|s| !self.router.current(s)) {
                for y in rect.y..rect.y + rect.h {
                    let start = y as usize * width as usize + rect.x as usize;
                    out[start..start + rect.w as usize].fill(0);
                }
                *session = None;
            }
        }
        Some(submitted)
    }
    pub fn compose(&mut self, layout: Layout, width: u32, height: u32, out: &mut [u32]) -> bool {
        self.compose_sessions(layout, width, height, out).is_some()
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
        self.begin_checked(None, pointer, rects, x, y)
    }
    /// Native input may address only the session represented by the last
    /// submitted raster. Recheck after refreshing receiver state.
    pub fn begin_visible(&mut self, expected: Session, pointer: u64, rects: [Rect; 2], x: f64, y: f64) -> Option<Contact> {
        self.begin_checked(Some(expected), pointer, rects, x, y)
    }
    fn begin_checked(&mut self, expected: Option<Session>, pointer: u64, rects: [Rect; 2], x: f64, y: f64) -> Option<Contact> {
        self.prepare();
        if expected.is_some_and(|s| !self.router.current(s)) {
            return None;
        }
        let contact = self.router.begin(pointer, rects, x, y)?;
        if expected.is_none_or(|s| s == contact.session) && self.dispatch(contact) {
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
    pub fn cancel_input(&mut self) {
        self.prepare();
        for release in self.router.cancel_input().into_iter().flatten() {
            self.dispatch(release);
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
/// Shared native window backend. Does not create listeners or devices.
/// Mouse capture uses pointer 1; physical multitouch is a later adapter.
impl Backend for SplitBinding {
    fn poll(&mut self) {
        for (i, result) in SplitBinding::poll(self, Instant::now())
            .into_iter()
            .enumerate()
        {
            if let Err(error) = result {
                if self.reported_errors[i].as_ref() != Some(&error) {
                    eprintln!("split pane {:?}: {error}", [Pane::A, Pane::B][i]);
                    self.reported_errors[i] = Some(error);
                }
            } else if self.slots[i].as_ref().is_some_and(|s| s.frame.is_some()) {
                self.reported_errors[i] = None;
            }
        }
    }
    fn compose(&mut self, layout: Layout, size: (u32, u32), pixels: &mut [u32]) -> [Option<Session>; 2] {
        self.compose_sessions(layout, size.0, size.1, pixels)
            .unwrap_or_else(|| {
                pixels.fill(0);
                [None; 2]
            })
    }
    fn current(&mut self, session: Session) -> bool {
        self.session(session.pane) == Some(session)
    }
    fn focus(&mut self) -> Option<Session> {
        self.prepare();
        self.router.keyboard()
    }
    fn begin(&mut self, expected: Session, rects: [Rect; 2], x: f64, y: f64) {
        self.begin_visible(expected, 1, rects, x, y);
    }
    fn update(&mut self, rects: [Rect; 2], pos: Option<(f64, f64)>, down: bool) {
        SplitBinding::update(self, 1, rects, pos, down);
    }
    fn cancel_input(&mut self) {
        SplitBinding::cancel_input(self);
    }
    fn finish(&mut self) {
        // Terminal capture cleanup precedes input cleanup and is synchronous,
        // even if the caller retains this binding after the window closes.
        // Revoke every focus grant and live lease, but keep receivers bound
        // and leave persistent consent untouched.
        let _ = self.grant_speaker(None);
        let _ = self.grant_microphone(None);
        SplitBinding::cancel_input(self);
    }
    fn keyboard(&mut self, expected: Session, action: Action) {
        SplitBinding::keyboard(self, expected, action);
    }
}

/// Opt-in native CPU presenter for caller-owned receiver instances. The caller
/// is responsible for transport lifecycle, sole queue consumption and running
/// this function on the UI thread. No microphone or speaker is opened here.
pub fn run_native(binding: &mut SplitBinding, smoke: bool) -> Result<(), Box<dyn std::error::Error>> {
    split_window::run(binding, "CatPlay receiver split | Tab layout | Esc", smoke)
}

impl Drop for SplitBinding {
    fn drop(&mut self) {
        self.unbind(Pane::A);
        self.unbind(Pane::B);
    }
}
