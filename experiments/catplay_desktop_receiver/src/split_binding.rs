//! Offline reference adapter from independent real Desktop receivers to the
//! split presentation policy. No transport, device or native window creation.
//! All adapter operations belong to one presentation thread. Each receiver
//! retains its own bounded protocol queue and codec state.
use crate::{
    Desktop,
    split_decode::{CpuRaster, Job, Lane},
};
use catplay_desktop::{
    PresentationSource,
    input::Action,
    split::{Channel, Contact, Grant, Layout, Pane, Raster, Rect, Router, Session, Surface},
    split_audio::{Activity, MixMode, plan},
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

/// Bounded stereo scratch per source. Matches one receiver callback chunk.
const MIX_SAMPLES: usize = 1024;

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

/// Epoch-bound receiver read. Activity describes exactly this PCM interval.
/// No stream means nothing to consume and Idle evidence; a stale epoch or
/// denied output refuses the read without consuming.
fn read_pane(source: &Desktop, out: &mut [i16]) -> Option<Activity> {
    let Some((id, _)) = source.audio_format() else {
        out.fill(0);
        return Some(Activity::Idle);
    };
    let epoch = source.audio_epoch(id);
    source.read_pcm_epoch_activity(id, epoch, out)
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
    /// Primary exclusive speaker destination. `None` means no speaker output.
    speaker: Option<Grant>,
    /// Explicit second speaker destination, only used in purpose-aware mode.
    shared: Option<Grant>,
    mix_mode: MixMode,
}

/// Evidence and effective gains for the PCM returned by one `read_audio`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioMix {
    pub primary: Grant,
    pub shared: Option<Grant>,
    /// Receiver-local effective activity sampled with the PCM.
    pub activity: [Activity; 2],
    /// Nonnegative Q15 gains actually applied to each pane.
    pub gains: [i32; 2],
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
        self.forget_grants(pane);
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
        self.forget_grants(pane);
    }
    /// Drop adapter bookkeeping for grants owned by a retired pane. The router
    /// already cleared them; keeping a stale copy could authorize a later read.
    fn forget_grants(&mut self, pane: Pane) {
        if self.speaker.is_some_and(|g| g.session.pane == pane) {
            self.speaker = None;
            // A purpose-aware share is meaningful only alongside its primary.
            self.revoke_shared_speaker();
        }
        if self.shared.is_some_and(|g| g.session.pane == pane) {
            self.shared = None;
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
    /// Last decode-lane failure reported for `pane` through `Backend::poll`,
    /// or `None` when the pane has presented a frame since (or was rebound).
    /// A failure retires only its own pane; the peer keeps presenting. The
    /// inherent `poll` returns the error directly and does not record here.
    pub fn pane_error(&self, pane: Pane) -> Option<&str> {
        self.reported_errors[index(pane)].as_deref()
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
    /// microphone focus. At most one primary speaker grant exists (exclusive
    /// default); any purpose-aware share is revoked with it.
    pub fn grant_speaker(&mut self, target: Option<Session>) -> Result<Option<Grant>, &'static str> {
        self.prepare();
        if target.is_some_and(|s| !self.router.current(s)) {
            return Err("stale speaker focus target");
        }
        for slot in self.slots.iter().flatten() {
            slot.source.0.lock().unwrap().revoke_split_audio_focus();
        }
        let grant = self.router.grant(Channel::Audio, target)?;
        self.speaker = grant;
        self.shared = None;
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
            self.speaker = None;
            return Err("speaker focus target unavailable");
        }
        Ok(Some(grant))
    }

    /// Current speaker mix mode. Exclusive is the safe default.
    pub fn mix_mode(&self) -> MixMode {
        self.mix_mode
    }

    /// Explicitly opt in to purpose-aware mixing. Leaving purpose-aware mode
    /// synchronously revokes the shared destination; returning to exclusive
    /// never reuses the old share.
    pub fn set_mix_mode(&mut self, mode: MixMode) {
        if self.mix_mode == mode {
            return;
        }
        self.mix_mode = mode;
        if mode == MixMode::Exclusive {
            self.revoke_shared_speaker();
        }
    }

    fn revoke_shared_speaker(&mut self) {
        if let Some(grant) = self.shared.take() {
            if let Some(slot) = self.slots[index(grant.session.pane)].as_ref() {
                slot.source.0.lock().unwrap().revoke_split_audio_focus();
            }
        }
        let _ = self.router.grant_shared_audio(None);
    }

    /// Explicitly consent a second speaker destination. Requires opt-in
    /// purpose-aware mode plus an existing primary grant; each destination is
    /// independently revocable. Never implied by protocol ownership.
    pub fn grant_speaker_shared(&mut self, target: Option<Session>) -> Result<Option<Grant>, &'static str> {
        self.prepare();
        if self.mix_mode != MixMode::PurposeAware {
            return Err("shared speaker requires purpose-aware mode");
        }
        if self.speaker.is_none() {
            return Err("shared speaker requires a primary grant");
        }
        if target.is_some_and(|s| !self.router.current(s)) {
            return Err("stale shared speaker target");
        }
        self.revoke_shared_speaker();
        let grant = self.router.grant_shared_audio(target)?;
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
            let _ = self.router.grant_shared_audio(None);
            return Err("shared speaker target unavailable");
        }
        self.shared = Some(grant);
        Ok(Some(grant))
    }

    /// Read one bounded stereo interval from the granted source(s). Exclusive
    /// mode reads only the primary receiver; purpose-aware mode reads the
    /// shared receiver too. Activity is sampled by the same epoch-bound read
    /// that consumes the PCM, and grants are revalidated before output.
    /// Returns `None` and silence when no valid primary grant exists or a
    /// revocation invalidates the interval; never routes an ungranted source.
    pub fn read_audio(&mut self, out: &mut [i16]) -> Option<AudioMix> {
        out.fill(0);
        if out.len() % 2 != 0 {
            return None;
        }
        self.prepare();
        let Some(primary) = self.speaker else {
            return None;
        };
        if !self.speaker_grant_valid(primary) {
            return None;
        }
        let mut last = AudioMix {
            primary,
            shared: None,
            activity: [Activity::Unknown; 2],
            gains: [0, 0],
        };
        let mut offset = 0;
        while offset < out.len() {
            let end = (offset + MIX_SAMPLES).min(out.len());
            let len = end - offset;
            // Pane-indexed PCM: the policy's gains are indexed by pane, so a
            // primary on B must never be mixed with A's gain.
            let mut pcm = [[0i16; MIX_SAMPLES]; 2];
            let mut activity = [Activity::Unknown; 2];
            let Some(source) = self.slots[index(primary.session.pane)].as_ref().map(|s| s.source.clone()) else {
                out.fill(0);
                return None;
            };
            let Some(a_activity) = read_pane(&source, &mut pcm[index(primary.session.pane)][..len]) else {
                out.fill(0);
                return None;
            };
            activity[index(primary.session.pane)] = a_activity;
            let mut shared = None;
            if self.mix_mode == MixMode::PurposeAware {
                let candidate = self.shared;
                if let Some(grant) = candidate.filter(|g| self.speaker_grant_valid(*g)) {
                    if let Some(source) = self.slots[index(grant.session.pane)].as_ref().map(|s| s.source.clone()) {
                        if let Some(b_activity) = read_pane(&source, &mut pcm[index(grant.session.pane)][..len]) {
                            activity[index(grant.session.pane)] = b_activity;
                            shared = Some(grant);
                        }
                        // A refused shared read stays Unknown: the policy
                        // falls back to the exclusive primary, never routes.
                    }
                }
            }
            // Revalidate after the read; a revocation must not leak samples.
            if !self.speaker_grant_valid(primary) {
                out.fill(0);
                return None;
            }
            if let Some(grant) = shared {
                if !self.speaker_grant_valid(grant) {
                    pcm[index(grant.session.pane)].fill(0);
                    activity[index(grant.session.pane)] = Activity::Unknown;
                    shared = None;
                }
            }
            let mix = plan(self.mix_mode, Some(primary.session.pane), activity);
            if !mix.mix_into(&pcm[0][..len], &pcm[1][..len], &mut out[offset..end]) {
                out.fill(0);
                return None;
            }
            last = AudioMix {
                primary,
                shared,
                activity,
                gains: mix.gains_q15(),
            };
            offset = end;
        }
        Some(last)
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
    /// fresh recorder under its existing duplex negotiation. Capture stays a
    /// single explicit destination: sharing one capture across destinations
    /// needs independent per-destination consent, echo reference and
    /// mix-minus isolation first, and playback is never fed into it.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ALT_PROMPT_HOLD_CHUNKS, Audio, AudioRole, Desktop, OUTPUT_CHANNELS, OUTPUT_RATE, Player};
    use catplay_carplay::{
        audio::{AudioPlayer, AudioPlayerEvent, AudioStreamBasicDescription, RingBuffer, RingProducer},
        msg::{AudioType, StreamType},
    };
    use catplay_desktop::audio::{AudioConverter, AudioSpec};
    use catplay_desktop_mic::{MicrophoneConfig, MicrophonePermission};
    use std::time::Duration;

    const UNITY: i32 = 32768;

    fn pcm() -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(OUTPUT_RATE, 16, 16, OUTPUT_CHANNELS as u8, false)
    }

    struct Source {
        desktop: Desktop,
        // Kept alive: dropping the player closes its audio slot.
        _player: Player,
        producer: RingProducer<i16>,
    }

    fn source_with(desktop: Desktop) -> Source {
        {
            let mut s = desktop.0.lock().unwrap();
            s.visible = true;
            s.configured = true;
            s.main_audio_visible = true;
            s.alt_audio_visible = true;
            s.session = Some(s.next());
            s.screen = Some(s.next());
            s.reset_video();
        }
        let format = pcm();
        let (producer, ring) = RingBuffer::<i16>::spsc(4096);
        let mut s = desktop.0.lock().unwrap();
        let id = s.next();
        let converter = AudioConverter::new(
            AudioSpec::new(format.sample_rate, format.channels_per_frame as u16),
            AudioSpec::new(OUTPUT_RATE, OUTPUT_CHANNELS),
        )
        .unwrap();
        *s.audio_slot_mut(AudioRole::Main) = Some(Audio {
            id,
            _role: AudioRole::Main,
            _stream_type: StreamType::MainAudio,
            audio_type: AudioType::Default,
            format,
            latency: Duration::from_millis(250),
            ring: None,
            playing: false,
            converter,
            overflow_converter_resets: 0,
            silent_run_chunks: ALT_PROMPT_HOLD_CHUNKS,
            duplex_stream: None,
        });
        drop(s);
        let mut player = Player { desktop: desktop.clone(), id };
        player.init(ring, format).unwrap();
        player.on_event(AudioPlayerEvent::Start);
        Source { desktop, _player: player, producer }
    }

    fn source() -> Source {
        source_with(Desktop::new())
    }

    fn mic_source() -> Source {
        source_with(Desktop::with_microphone_source(
            MicrophonePermission::grant_user_consent(),
            || (MicrophoneConfig::default(), catplay_desktop_mic::SyntheticMicrophoneSource::new()),
        ))
    }

    fn set_type(source: &Source, audio_type: AudioType) {
        source.desktop.0.lock().unwrap().main_audio.as_mut().unwrap().audio_type = audio_type;
    }

    fn readable(source: &Source) -> usize {
        let mut s = source.desktop.0.lock().unwrap();
        s.main_audio.as_mut().unwrap().ring.as_mut().unwrap().stat().readable
    }

    /// Bind a receiver and install one synthetic current frame so grants do not
    /// depend on the decode lane. Incarnations are explicit and never reused.
    fn bind_frame(binding: &mut SplitBinding, pane: Pane, source: &Source, incarnation: u64) -> Session {
        binding.bind(pane, source.desktop.clone()).unwrap();
        let active = active(&source.desktop).unwrap();
        let session = Session {
            pane,
            incarnation,
            generation: active.generation,
        };
        let slot = binding.slots[index(pane)].as_mut().unwrap();
        slot.active = Some(active);
        slot.frame = Some(BoundFrame {
            session,
            active,
            decoded: CpuRaster {
                width: 1,
                height: 1,
                pixels: vec![0],
            },
        });
        binding.session(pane).unwrap()
    }

    #[test]
    fn exclusive_grant_routes_only_its_own_receiver() {
        let mut binding = SplitBinding::default();
        let mut a = source();
        let mut b = source();
        let sa = bind_frame(&mut binding, Pane::A, &a, 1);
        let sb = bind_frame(&mut binding, Pane::B, &b, 1);
        assert_eq!(binding.mix_mode(), MixMode::Exclusive);
        // No grant: no read and no consumption.
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mut out = [7i16; 4];
        assert_eq!(binding.read_audio(&mut out), None);
        assert_eq!(out, [0; 4]);
        assert_eq!((readable(&a), readable(&b)), (4, 4));
        // Grant A: only A is read; B keeps its queue. The grant transition
        // starts from an empty queue, so write after it.
        let ga = binding.grant_speaker(Some(sa)).unwrap().unwrap();
        a.producer.write(&[1000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.primary, ga);
        assert_eq!(mix.gains, [UNITY, 0]);
        assert_eq!(out, [1000; 4]);
        assert_eq!(readable(&a), 0);
        assert_eq!(readable(&b), 4);
        // Moving the grant drains the old queue, never the peer.
        a.producer.write(&[3000; 4]);
        let gb = binding.grant_speaker(Some(sb)).unwrap().unwrap();
        assert!(!binding.speaker_grant_valid(ga));
        assert_eq!(readable(&a), 0);
        b.producer.write(&[2000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.primary, gb);
        assert_eq!(out, [2000; 4]);
    }

    #[test]
    fn purpose_aware_is_opt_in_and_plans_from_activity() {
        let mut binding = SplitBinding::default();
        let mut a = source();
        let mut b = source();
        let sa = bind_frame(&mut binding, Pane::A, &a, 1);
        let sb = bind_frame(&mut binding, Pane::B, &b, 1);
        let ga = binding.grant_speaker(Some(sa)).unwrap().unwrap();
        // The share is rejected until explicit opt-in.
        assert!(binding.grant_speaker_shared(Some(sb)).is_err());
        binding.set_mix_mode(MixMode::PurposeAware);
        // It requires a primary grant and a distinct destination.
        assert!(binding.grant_speaker_shared(Some(sa)).is_err());
        let gb = binding.grant_speaker_shared(Some(sb)).unwrap().unwrap();
        assert!(binding.speaker_grant_valid(ga) && binding.speaker_grant_valid(gb));
        let mut out = [0i16; 4];

        // Media + media: half gain each.
        set_type(&a, AudioType::Media);
        set_type(&b, AudioType::Media);
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.shared, Some(gb));
        assert_eq!(mix.activity, [Activity::Media, Activity::Media]);
        assert_eq!(mix.gains, [UNITY / 2; 2]);
        assert_eq!(out, [1500; 4]);

        // Prompt wins three quarters over media.
        set_type(&a, AudioType::Alert);
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.activity, [Activity::Prompt, Activity::Media]);
        assert_eq!(mix.gains, [UNITY * 3 / 4, UNITY / 4]);
        assert_eq!(out, [1250; 4]);

        // A call/recognition source keeps the foreground.
        set_type(&a, AudioType::Telephony);
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.activity, [Activity::Interactive, Activity::Media]);
        assert_eq!(mix.gains, [UNITY, 0]);
        assert_eq!(out, [1000; 4]);

        // Unknown purpose neither ducks the primary nor routes the peer.
        set_type(&a, AudioType::Default);
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.activity, [Activity::Unknown, Activity::Media]);
        assert_eq!(mix.gains, [UNITY, 0], "unknown purpose ducked or routed");
        assert_eq!(out, [1000; 4]);

        // Leaving opt-in mode revokes the share synchronously.
        binding.set_mix_mode(MixMode::Exclusive);
        assert!(!binding.speaker_grant_valid(gb));
        assert!(binding.speaker_grant_valid(ga));
        a.producer.write(&[1000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.shared, None);
        assert_eq!(mix.gains, [UNITY, 0]);
        assert_eq!(out, [1000; 4]);
    }

    #[test]
    fn idle_source_never_ducks_or_blocks_the_active_peer() {
        let mut binding = SplitBinding::default();
        let a = source();
        let mut b = source();
        let sa = bind_frame(&mut binding, Pane::A, &a, 1);
        let sb = bind_frame(&mut binding, Pane::B, &b, 1);
        binding.grant_speaker(Some(sa)).unwrap();
        binding.set_mix_mode(MixMode::PurposeAware);
        binding.grant_speaker_shared(Some(sb)).unwrap();
        set_type(&a, AudioType::Media);
        set_type(&b, AudioType::Media);
        // A is negotiated media but produces nothing: Idle must not duck B.
        b.producer.write(&[2000; 4]);
        let mut out = [0i16; 4];
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.activity, [Activity::Idle, Activity::Media]);
        assert_eq!(mix.gains, [0, UNITY]);
        assert_eq!(out, [2000; 4]);
    }

    #[test]
    fn revocation_fences_reads_and_stale_grants() {
        let mut binding = SplitBinding::default();
        let mut a = source();
        let mut b = source();
        let sa = bind_frame(&mut binding, Pane::A, &a, 1);
        let sb = bind_frame(&mut binding, Pane::B, &b, 1);
        let ga = binding.grant_speaker(Some(sa)).unwrap().unwrap();
        a.producer.write(&[1000; 4]);
        let mut out = [0i16; 4];
        assert!(binding.read_audio(&mut out).is_some());
        // External output permission loss refuses the interval.
        a.desktop.set_speaker_output_owned(false);
        assert!(!binding.speaker_grant_valid(ga));
        a.producer.write(&[1000; 4]);
        out = [7; 4];
        assert_eq!(binding.read_audio(&mut out), None);
        assert_eq!(out, [0; 4]);
        a.desktop.set_speaker_output_owned(true);
        // Explicit revocation drains queued output and invalidates the grant.
        a.producer.write(&[1111; 4]);
        assert!(binding.grant_speaker(None).unwrap().is_none());
        assert!(!binding.speaker_grant_valid(ga));
        assert_eq!(readable(&a), 0, "revocation did not drain queued output");
        out = [7; 4];
        assert_eq!(binding.read_audio(&mut out), None);
        assert_eq!(out, [0; 4]);
        // A/B/A never revives an old grant.
        let ga2 = binding.grant_speaker(Some(sa)).unwrap().unwrap();
        assert_ne!(ga, ga2);
        a.producer.write(&[2222; 4]);
        assert_eq!(binding.read_audio(&mut out).unwrap().primary, ga2);
        assert_eq!(out, [2222; 4]);

        // Revoking only the share leaves the primary untouched.
        binding.set_mix_mode(MixMode::PurposeAware);
        set_type(&a, AudioType::Media);
        set_type(&b, AudioType::Media);
        let shared = binding.grant_speaker_shared(Some(sb)).unwrap().unwrap();
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        assert_eq!(binding.read_audio(&mut out).unwrap().gains, [UNITY / 2; 2]);
        assert!(binding.grant_speaker_shared(None).unwrap().is_none());
        assert!(!binding.speaker_grant_valid(shared));
        assert!(binding.speaker_grant_valid(ga2));
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mix = binding.read_audio(&mut out).unwrap();
        assert_eq!(mix.gains, [UNITY, 0]);
        assert_eq!(out, [1000; 4]);
        assert_eq!(readable(&b), 4, "exclusive read consumed the revoked share");
    }

    #[test]
    fn overlapping_numeric_ids_stay_receiver_isolated() {
        let mut binding = SplitBinding::default();
        let mut a = source();
        let mut b = source();
        assert_eq!(
            a.desktop.audio_format().unwrap().0,
            b.desktop.audio_format().unwrap().0,
            "test requires overlapping numeric ids"
        );
        let sa = bind_frame(&mut binding, Pane::A, &a, 1);
        let sb = bind_frame(&mut binding, Pane::B, &b, 1);
        let ga = binding.grant_speaker(Some(sa)).unwrap().unwrap();
        a.producer.write(&[1111; 4]);
        b.producer.write(&[2222; 4]);
        let mut out = [0i16; 4];
        assert_eq!(binding.read_audio(&mut out).unwrap().primary, ga);
        assert_eq!(out, [1111; 4]);
        assert_eq!(readable(&b), 4, "A consumed B through an equal numeric id");
        let gb = binding.grant_speaker(Some(sb)).unwrap().unwrap();
        b.producer.write(&[2222; 4]);
        assert_eq!(binding.read_audio(&mut out).unwrap().primary, gb);
        assert_eq!(out, [2222; 4]);
        assert_ne!(ga, gb);
    }

    #[test]
    fn capture_consent_stays_per_receiver_and_never_follows_playback() {
        let mut binding = SplitBinding::default();
        let mut a = mic_source();
        let mut b = mic_source();
        let sa = bind_frame(&mut binding, Pane::A, &a, 1);
        let sb = bind_frame(&mut binding, Pane::B, &b, 1);
        // Speaker consent grants no capture anywhere.
        binding.grant_speaker(Some(sa)).unwrap();
        assert!(!a.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        assert!(!b.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        // Explicit capture consent is exclusive and synchronously revocable.
        let mic_a = binding.grant_microphone(Some(sa)).unwrap().unwrap();
        assert!(binding.microphone_grant_valid(mic_a));
        assert!(a.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        assert!(!b.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        // Playback mixing never grants capture nor routes playback into it.
        binding.set_mix_mode(MixMode::PurposeAware);
        binding.grant_speaker_shared(Some(sb)).unwrap();
        set_type(&a, AudioType::Media);
        set_type(&b, AudioType::Media);
        a.producer.write(&[1000; 4]);
        b.producer.write(&[2000; 4]);
        let mut out = [0i16; 4];
        assert!(binding.read_audio(&mut out).is_some());
        assert!(binding.microphone_grant_valid(mic_a));
        assert!(!b.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        // Moving capture revokes the old lease; it never follows playback.
        let mic_b = binding.grant_microphone(Some(sb)).unwrap().unwrap();
        assert!(!binding.microphone_grant_valid(mic_a));
        assert!(binding.microphone_grant_valid(mic_b));
        assert!(!a.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        assert!(b.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        // Unbinding drops the claim without restoring implicit capture.
        binding.unbind(Pane::B);
        assert!(!binding.microphone_grant_valid(mic_b));
        assert!(!b.desktop.0.lock().unwrap().microphone_focus_allows_capture());
        assert!(b.desktop.microphone_enabled(), "persistent consent was destroyed");
    }

    #[test]
    fn split_binding_backend_poll_exposes_per_pane_failure_and_peer_continues() {
        use crate::split_decode::Lane;
        use catplay_desktop::{Frame, VideoCodec, split_window::Backend};

        fn push_frame(desktop: &Desktop) {
            let current = active(desktop).unwrap();
            desktop.0.lock().unwrap().queue.push(Frame {
                codec: VideoCodec::H264,
                ownership_epoch: current.epoch,
                generation: current.generation,
                pts_us: 0,
                keyframe: true,
                annex_b: vec![1],
            });
        }
        fn poll_until(binding: &mut SplitBinding, mut done: impl FnMut(&mut SplitBinding) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(binding) {
                Backend::poll(binding);
                assert!(Instant::now() < deadline, "poll did not reach expected state");
                std::thread::yield_now();
            }
        }

        let mut binding = SplitBinding::default();
        let a = source();
        let b = source();
        binding.bind(Pane::A, a.desktop.clone()).unwrap();
        let sb = bind_frame(&mut binding, Pane::B, &b, 7);
        // Deterministically failing decode lane for pane A only; the peer
        // lane is untouched. The real lane is dropped and disconnects.
        binding.lanes[0] =
            Some(Lane::spawn_with(|_| Err("injected decode failure".to_string())).unwrap());
        push_frame(&a.desktop);
        poll_until(&mut binding, |b| b.pane_error(Pane::A).is_some());
        assert_eq!(binding.pane_error(Pane::A), Some("injected decode failure"));
        assert_eq!(binding.pane_error(Pane::B), None);
        // The failure retired only pane A; B still presents its session.
        assert_eq!(binding.session(Pane::A), None);
        assert_eq!(binding.session(Pane::B), Some(sb));

        // A later successful decode on the same binding clears the report
        // once the pane presents again, still without disturbing B.
        binding.lanes[0] = Some(
            Lane::spawn_with(|_| {
                Ok(Some(CpuRaster {
                    width: 1,
                    height: 1,
                    pixels: vec![0],
                }))
            })
            .unwrap(),
        );
        push_frame(&a.desktop);
        poll_until(&mut binding, |b| b.session(Pane::A).is_some());
        assert_eq!(binding.pane_error(Pane::A), None);
        assert_eq!(binding.pane_error(Pane::B), None);
        assert_eq!(binding.session(Pane::B), Some(sb));
    }
}
