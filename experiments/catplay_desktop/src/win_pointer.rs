//! Minimal Windows WM_POINTER capture for minifb-hosted desktop frontend.
//!
//! minifb does not expose native touch/pointer events. This module subclasses
//! the Win32 window procedure to capture WM_POINTER* messages and suppress
//! synthesized mouse events (MI_WP_SIGNATURE) so mouse-as-touch fallback does
//! not double-emit when a real pointer contact is present.
//!
//! Captures at most two native contacts. Presentation selects the wire format
//! according to the session capability; never infers it from native pointers.

#![allow(non_snake_case, non_camel_case_types, clippy::missing_safety_doc)]

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerKind {
    Touch,
    Pen,
    Mouse,
    Other(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerPhase {
    Down,
    Update,
    Up,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerEvent {
    pub id: u32,
    pub kind: PointerKind,
    pub phase: PointerPhase,
    /// Client-local pixel coordinates.
    pub x: f64,
    pub y: f64,
}

const MAX_EVENTS: usize = 256;

#[derive(Default)]
struct PointerQueue {
    events: VecDeque<PointerEvent>,
    active: [Option<PointerEvent>; 2],
    mouse: Option<PointerEvent>,
    reset: bool,
}

impl PointerQueue {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn tracked(&self, id: u32) -> Option<PointerEvent> {
        self.mouse.filter(|e| e.id == id).or_else(|| self.active.iter().flatten().copied().find(|e| e.id == id))
    }

    fn push_event(&mut self, event: PointerEvent) {
        if !matches!(event.kind, PointerKind::Touch | PointerKind::Pen | PointerKind::Mouse) {
            return;
        }
        if matches!(event.kind, PointerKind::Mouse) {
            let existing = self.mouse.filter(|e| e.id == event.id).is_some();
            match event.phase {
                PointerPhase::Down if !existing => {}
                PointerPhase::Update | PointerPhase::Up | PointerPhase::Cancel if existing => {}
                _ => return,
            }
            if event.phase == PointerPhase::Update
                && self.events.back().is_some_and(|e| e.id == event.id && e.phase == PointerPhase::Update)
            {
                self.mouse = Some(event);
                *self.events.back_mut().expect("checked above") = event;
                return;
            }
            if self.events.len() == MAX_EVENTS {
                if let Some(i) = self.events.iter().position(|e| e.phase == PointerPhase::Update) {
                    self.events.remove(i);
                } else {
                    self.reset();
                    if event.phase != PointerPhase::Down { return; }
                }
            }
            self.mouse = match event.phase {
                PointerPhase::Down | PointerPhase::Update => Some(event),
                PointerPhase::Up | PointerPhase::Cancel => None,
            };
            self.events.push_back(event);
            return;
        }
        let existing = self.active.iter().position(|old| old.is_some_and(|e| e.id == event.id));
        let mut slot = match event.phase {
            PointerPhase::Down if existing.is_none() => match self.active.iter().position(Option::is_none) {
                Some(slot) => slot,
                None => return,
            },
            PointerPhase::Update | PointerPhase::Up | PointerPhase::Cancel => match existing {
                Some(slot) => slot,
                None => return,
            },
            _ => return,
        };
        if event.phase == PointerPhase::Update
            && self.events.back().is_some_and(|e| e.id == event.id && e.phase == PointerPhase::Update)
        {
            self.active[slot] = Some(event);
            *self.events.back_mut().expect("checked above") = event;
            return;
        }
        if self.events.len() == MAX_EVENTS {
            if let Some(i) = self.events.iter().position(|e| e.phase == PointerPhase::Update) {
                self.events.remove(i);
            } else {
                self.reset();
                if event.phase != PointerPhase::Down { return; }
                slot = 0;
            }
        }
        self.active[slot] = match event.phase {
            PointerPhase::Down | PointerPhase::Update => Some(event),
            PointerPhase::Up | PointerPhase::Cancel => None,
        };
        self.events.push_back(event);
    }

    fn reset(&mut self) {
        self.events.clear();
        self.active = [None; 2];
        self.mouse = None;
        self.reset = true;
    }

    fn drain(&mut self) -> (bool, Vec<PointerEvent>) {
        (std::mem::take(&mut self.reset), self.events.drain(..).collect())
    }
}

#[cfg(windows)]
mod win32_impl {
use super::*;
use std::{marker::PhantomData, rc::Rc, sync::Mutex};

type HWND = isize;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type UINT = u32;
type BOOL = i32;
type LONG_PTR = isize;

const GWLP_WNDPROC: i32 = -4;
const WM_POINTERUPDATE: UINT = 0x0245;
const WM_POINTERDOWN: UINT = 0x0246;
const WM_POINTERUP: UINT = 0x0247;
const WM_POINTERCAPTURECHANGED: UINT = 0x024C;
const WM_POINTERLEAVE: UINT = 0x024A;
const POINTER_FLAG_CANCELED: u32 = 0x00008000;
const SM_DIGITIZER: i32 = 94;
const SM_MAXIMUMTOUCHES: i32 = 95;
const NID_INTEGRATED_TOUCH: i32 = 0x01;
const NID_EXTERNAL_TOUCH: i32 = 0x02;
const NID_MULTI_INPUT: i32 = 0x40;
const NID_READY: i32 = 0x80;
const MI_WP_SIGNATURE: usize = 0xFF515700;
const MI_WP_SIGNATURE_MASK: usize = 0xFFFFFF00;
const PT_TOUCH: u32 = 2;
const PT_PEN: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct POINTER_INFO {
    pointerType: u32,
    pointerId: u32,
    frameId: u32,
    pointerFlags: u32,
    sourceDevice: isize,
    hwndTarget: HWND,
    ptPixelLocation: POINT,
    ptHimetricLocation: POINT,
    ptPixelLocationRaw: POINT,
    ptHimetricLocationRaw: POINT,
    dwTime: u32,
    historyCount: u32,
    InputData: i32,
    dwKeyStates: u32,
    PerformanceCount: u64,
    ButtonChangeType: u32,
}

type WNDPROC = unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM) -> LRESULT;

#[repr(C)]
#[derive(Clone,Copy,Default)]
struct DpiRect {left:i32,top:i32,right:i32,bottom:i32}
#[link(name = "user32")]
unsafe extern "system" {
    unsafe fn GetPointerInfo(pointerId: u32, pointerInfo: *mut POINTER_INFO) -> BOOL;
    unsafe fn GetSystemMetrics(nIndex: i32) -> i32;
    unsafe fn SetWindowLongPtrW(hWnd: HWND, nIndex: i32, dwNewLong: LONG_PTR) -> LONG_PTR;
    unsafe fn CallWindowProcW(lpPrevWndFunc: WNDPROC, hWnd: HWND, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    unsafe fn GetPropW(hWnd: HWND, lpString: *const u16) -> isize;
    unsafe fn SetPropW(hWnd: HWND, lpString: *const u16, hData: isize) -> BOOL;
    unsafe fn RemovePropW(hWnd: HWND, lpString: *const u16) -> isize;
    unsafe fn ScreenToClient(hWnd: HWND, lpPoint: *mut POINT) -> BOOL;
    unsafe fn GetMessageExtraInfo() -> LPARAM;
    unsafe fn GetForegroundWindow() -> HWND;
    unsafe fn GetKeyState(vk: i32) -> i16;
    unsafe fn SetCapture(hWnd: HWND) -> HWND;
    unsafe fn SetWindowPos(hWnd:HWND,after:HWND,x:i32,y:i32,cx:i32,cy:i32,flags:u32)->BOOL;
    unsafe fn GetWindowLongW(hWnd:HWND,index:i32)->i32;
    unsafe fn GetCapture() -> HWND;
    unsafe fn ReleaseCapture() -> BOOL;
}

struct State {
    prev_wndproc: isize,
    queue: PointerQueue,
    controls: crate::input::NativeControls,
    keymap: crate::input::Keymap,
}

static PROP: &[u16] = &[
    'C' as u16, 'a' as u16, 't' as u16, 'P' as u16, 'l' as u16, 'a' as u16, 'y' as u16, 'W' as u16, 'i' as u16, 'n' as u16,
    'P' as u16, 't' as u16, 'r' as u16, 0,
];

fn state(hwnd: HWND) -> Option<&'static Mutex<State>> {
    let ptr = unsafe { GetPropW(hwnd, PROP.as_ptr()) } as usize;
    if ptr == 0 { None } else { Some(unsafe { &*(ptr as *const Mutex<State>) }) }
}

fn pointer_kind(t: u32) -> PointerKind {
    match t {
        PT_TOUCH => PointerKind::Touch,
        PT_PEN => PointerKind::Pen,
        4 => PointerKind::Mouse,
        other => PointerKind::Other(other),
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(mutex) = state(hwnd) else {
        return 0;
    };
    let prev = {
        let Ok(guard) = mutex.lock() else { return 0; };
        unsafe { std::mem::transmute::<LONG_PTR, WNDPROC>(guard.prev_wndproc) }
    };

    // Forward WM_DPICHANGED to minifb first; preserve its own native size
    // bookkeeping. A fullscreen popup must follow monitor bounds rather than
    // the windowed suggested rectangle. No receiver state lock is held here.
    if msg==0x02e0 && lparam!=0 {
        let suggested=unsafe{*(lparam as *const DpiRect)};
        let result=unsafe{CallWindowProcW(prev,hwnd,msg,wparam,lparam)};
        let style=unsafe{GetWindowLongW(hwnd,-16)} as u32;
        let mut target=suggested;
        let fullscreen=style&0x80000000!=0 && style&0x00cf0000==0;
        if fullscreen {
            use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO, MONITOR_DEFAULTTONEAREST, MonitorFromRect};
            let monitor=unsafe{MonitorFromRect(&suggested as *const DpiRect as *const windows::Win32::Foundation::RECT, MONITOR_DEFAULTTONEAREST)};
            if !monitor.is_invalid() {
                let mut info=MONITORINFO{cbSize:std::mem::size_of::<MONITORINFO>() as u32, ..Default::default()};
                if unsafe{GetMonitorInfoW(monitor,&mut info)}.as_bool() {
                    target=DpiRect{left:info.rcMonitor.left,top:info.rcMonitor.top,right:info.rcMonitor.right,bottom:info.rcMonitor.bottom};
                } else {
                    return result;
                }
            } else {
                return result;
            }
        }
        if target.right>target.left && target.bottom>target.top {
            unsafe{SetWindowPos(hwnd,0,target.left,target.top,target.right-target.left,target.bottom-target.top,0x0004|0x0010);}
        }
        return result;
    }
    // The existing window subclass also observes only local consumer/rotary
    // input. Do not register global hotkeys or raw-input sinks.
    if let Ok(mut guard) = mutex.lock() {
        if msg == 0x0008 || (msg == 0x0006 && wparam & 0xffff == 0) {
            guard.controls.focus_lost();
        }
        if guard.controls.enabled() && unsafe { GetForegroundWindow() } == hwnd {
            use crate::input::{app_command, media_virtual_key};
            let action = match msg {
                0x0319 => app_command(((lparam as usize >> 16) & 0x0fff) as u16),
                // minifb consumes WM_KEYDOWN, so intercept supported media VKs
                // directly; suppress repeated keydowns and duplicate translation.
                0x0100 | 0x0104 => {
                    let repeat = lparam as usize & (1 << 30) != 0;
                    if let Some(action) = media_virtual_key(wparam) {
                        if repeat { return 0; }
                        Some(action)
                    } else {
                        // Do not synthesize projection navigation from shortcuts.
                        let modified = [0x10,0x11,0x12,0x5b,0x5c].iter().any(|&vk| unsafe { GetKeyState(vk) } < 0);
                        if !modified && msg == 0x0100 {
                            crate::input::virtual_key_name(wparam)
                                .and_then(|name| guard.keymap.get(&name))
                                .filter(|action| !repeat || action.repeatable())
                        } else { None }
                    }
                }
                0x020a if unsafe { GetMessageExtraInfo() } as usize & MI_WP_SIGNATURE_MASK != MI_WP_SIGNATURE => {
                    guard.controls.wheel(((wparam >> 16) as u16) as i16);
                    return 0;
                }
                _ => None,
            };
            if let Some(action) = action {
                guard.controls.push(action);
                if msg == 0x0319 { return 1; }
                if crate::input::media_virtual_key(wparam).is_some() { return 0; }
            }
        }
    }

    match msg {
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED | WM_POINTERLEAVE => {
            let pointer_id = (wparam & 0xFFFF) as u32;
            let mut info = POINTER_INFO::default();
            let got_info = unsafe { GetPointerInfo(pointer_id, &mut info) } != 0;
            let phase = if got_info && info.pointerFlags & POINTER_FLAG_CANCELED != 0 { PointerPhase::Cancel } else { match msg {
                WM_POINTERDOWN => PointerPhase::Down,
                WM_POINTERUP => PointerPhase::Up,
                WM_POINTERCAPTURECHANGED | WM_POINTERLEAVE => PointerPhase::Cancel,
                _ => PointerPhase::Update,
            }};
            let (kind, x, y, has_pos) = if got_info {
                let mut pt = info.ptPixelLocation;
                let converted = unsafe { ScreenToClient(hwnd, &mut pt) } != 0;
                (
                    pointer_kind(info.pointerType),
                    f64::from(pt.x),
                    f64::from(pt.y),
                    converted,
                )
            } else {
                (PointerKind::Other(0), 0.0, 0.0, false)
            };

            if let Ok(mut guard) = mutex.lock() {
                let tracked = guard.queue.tracked(pointer_id);
                let is_cancel_like = matches!(phase, PointerPhase::Up | PointerPhase::Cancel);
                if !has_pos && !(tracked.is_some() && is_cancel_like) {
                    // No reliable info; ignore unless it's a terminal event for tracked contact.
                } else {
                    let (ex, ey) = if has_pos {
                        (x, y)
                    } else if let Some(last) = tracked {
                        (last.x, last.y)
                    } else {
                        (0.0, 0.0)
                    };
                    let ekind = tracked.map(|last| last.kind).unwrap_or(kind);
                    guard.queue.push_event(PointerEvent {
                        id: pointer_id,
                        kind: ekind,
                        phase,
                        x: ex,
                        y: ey,
                    });
                }
            }
            // Let minifb/DefWindowProc also process; we only observe.
        }
        0x0215 => { // WM_CAPTURECHANGED, cancel only a still-held mouse.
            if let Ok(mut guard) = mutex.lock() {
                if let Some(mut last) = guard.queue.tracked(u32::MAX) {
                    last.phase = PointerPhase::Cancel;
                    guard.queue.push_event(last);
                }
            }
        }
        0x0008 | 0x001F => { // WM_KILLFOCUS / WM_CANCELMODE
            if let Ok(mut guard) = mutex.lock() { guard.queue.reset(); }
        }
        0x0200..=0x020E => {
            // Suppress synthesized mouse from touch/pen to avoid double input.
            let extra = unsafe { GetMessageExtraInfo() } as usize;
            if extra & MI_WP_SIGNATURE_MASK == MI_WP_SIGNATURE {
                return 0;
            }
            // Preserve both edges even if a full click happens inside one
            // window.update(). Use a reserved ID outside WM_POINTER's range.
            let phase = match msg {
                0x0201 | 0x0203 => Some(PointerPhase::Down), // LBUTTONDOWN/DBLCLK
                0x0202 => Some(PointerPhase::Up),
                0x0200 => Some(PointerPhase::Update),
                _ => None,
            };
            if let Some(phase) = phase {
                if let Ok(mut guard) = mutex.lock() {
                    guard.queue.push_event(PointerEvent {
                        id: u32::MAX, kind: PointerKind::Mouse, phase,
                        x: f64::from(lparam as i16),
                        y: f64::from((lparam >> 16) as i16),
                    });
                }
                // Capture while dragging; release outside the lock because
                // these Win32 calls may synchronously reenter the subclass.
                if phase == PointerPhase::Down {
                    unsafe { SetCapture(hwnd); }
                } else if phase == PointerPhase::Up && unsafe { GetCapture() } == hwnd {
                    unsafe { ReleaseCapture(); }
                }
            }
        }
        _ => {}
    }

    unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
}

pub struct Capture {
    hwnd: HWND,
    state: &'static Mutex<State>,
    // HWND subclass must be restored on its installing thread.
    _thread_bound: PhantomData<Rc<()>>,
}

impl Capture {
    /// Installs a WndProc subclass on `hwnd`. Call on the window thread.
    pub unsafe fn install(hwnd: HWND) -> Option<Self> {
        if hwnd == 0 || unsafe { GetPropW(hwnd, PROP.as_ptr()) } != 0 {
            return None;
        }
        let boxed = Box::new(Mutex::new(State {
            prev_wndproc: 0,
            queue: PointerQueue::default(),
            controls: crate::input::NativeControls::default(),
            keymap: crate::input::Keymap::default(),
        }));
        let ptr = Box::into_raw(boxed);
        if unsafe { SetPropW(hwnd, PROP.as_ptr(), ptr as isize) } == 0 {
            drop(unsafe { Box::from_raw(ptr) });
            return None;
        }
        let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wndproc as *const () as LONG_PTR) };
        if prev == 0 {
            unsafe { RemovePropW(hwnd, PROP.as_ptr()) };
            drop(unsafe { Box::from_raw(ptr) });
            return None;
        }
        let state = unsafe { &*ptr };
        if let Ok(mut guard) = state.lock() {
            guard.prev_wndproc = prev;
        }
        Some(Self { hwnd, state, _thread_bound: PhantomData })
    }

    pub fn set_keymap(&self, keymap: crate::input::Keymap) {
        if let Ok(mut guard) = self.state.lock() { guard.keymap = keymap; }
    }

    /// Called on the window thread after focus/overlay/generation checks.
    pub fn controls(&self, enabled: bool) -> (bool, Vec<crate::input::Action>) {
        let Ok(mut guard) = self.state.lock() else { return (true, Vec::new()); };
        guard.controls.drain(enabled)
    }

    /// A successful subclass alone doesn't imply a multi-contact digitizer.
    pub fn supports_multitouch(&self) -> bool {
        let digitizer = unsafe { GetSystemMetrics(SM_DIGITIZER) };
        digitizer & (NID_READY | NID_MULTI_INPUT) == (NID_READY | NID_MULTI_INPUT)
            && digitizer & (NID_INTEGRATED_TOUCH | NID_EXTERNAL_TOUCH) != 0
            && unsafe { GetSystemMetrics(SM_MAXIMUMTOUCHES) } >= 2
    }

    pub fn drain(&self) -> (bool, Vec<PointerEvent>) {
        let Ok(mut guard) = self.state.lock() else { return (true, Vec::new()); };
        guard.queue.drain()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let prev = self.state.lock().ok().map(|g| g.prev_wndproc).unwrap_or(0);
        if prev != 0 {
            unsafe { SetWindowLongPtrW(self.hwnd, GWLP_WNDPROC, prev) };
        }
        unsafe { RemovePropW(self.hwnd, PROP.as_ptr()) };
        // Safety: after restoring WndProc and removing prop, no new callbacks
        // will dereference the state. Any in-flight callback on this thread has
        // already returned before drop runs.
        let ptr = self.state as *const Mutex<State> as *mut Mutex<State>;
        drop(unsafe { Box::from_raw(ptr) });
    }
}

}

#[cfg(windows)]
pub use win32_impl::Capture;

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: u32, phase: PointerPhase, x: f64, y: f64) -> PointerEvent {
        PointerEvent { id, kind: PointerKind::Touch, phase, x, y }
    }

    #[test]
    fn rapid_mouse_edges_survive_same_drain() {
        let mut q = PointerQueue::default();
        let mut click = PointerEvent { id: u32::MAX, kind: PointerKind::Mouse,
            phase: PointerPhase::Down, x: 10., y: 20. };
        q.push_event(click);
        click.phase = PointerPhase::Up;
        q.push_event(click);
        let (reset, events) = q.drain();
        assert!(!reset);
        assert_eq!(events.len(),2);
        assert_eq!(events[0].phase,PointerPhase::Down);
        assert_eq!(events[1].phase,PointerPhase::Up);
    }

    #[test]
    fn queue_overflow_keeps_terminal_release() {
        let mut s = PointerQueue::default();
        s.push_event(ev(1, PointerPhase::Down, 0.0, 0.0));
        for i in 0..300 {
            s.push_event(ev(1, PointerPhase::Update, i as f64, 0.0));
        }
        s.push_event(ev(1, PointerPhase::Up, 999.0, 0.0));
        let (reset, events) = s.drain();
        assert!(!reset);
        assert_eq!(events.first().unwrap().phase, PointerPhase::Down);
        assert_eq!(events.last().unwrap().phase, PointerPhase::Up);
        assert!(events.len() <= MAX_EVENTS);
    }

    #[test]
    fn capture_loss_terminal_for_tracked_contact_clears_state() {
        let mut s = PointerQueue::default();
        s.push_event(ev(7, PointerPhase::Down, 10.0, 20.0));
        s.push_event(ev(7, PointerPhase::Update, 11.0, 21.0));
        s.push_event(ev(7, PointerPhase::Cancel, 11.0, 21.0));
        assert!(s.active.iter().all(Option::is_none));
        assert_eq!(s.events.back().unwrap().phase, PointerPhase::Cancel);
    }

    #[test]
    fn two_contacts_and_hover_or_third_are_bounded() {
        let mut s = PointerQueue::default();
        s.push_event(ev(2, PointerPhase::Update, 0.0, 0.0));
        assert!(s.events.is_empty());
        s.push_event(ev(1, PointerPhase::Down, 0.0, 0.0));
        s.push_event(ev(2, PointerPhase::Down, 1.0, 1.0));
        s.push_event(ev(3, PointerPhase::Down, 1.0, 1.0));
        s.push_event(ev(2, PointerPhase::Update, 2.0, 2.0));
        s.push_event(ev(1, PointerPhase::Cancel, 0.0, 0.0));
        assert_eq!(s.events.len(), 4);
        assert!(s.active[0].is_none());
        assert_eq!(s.active[1].unwrap().id, 2);
        s.reset();
        assert!(s.active.iter().all(Option::is_none));
        assert_eq!(s.drain(), (true, vec![]));
    }

    #[test]
    fn boundary_only_overflow_requires_presentation_reset() {
        let mut s = PointerQueue::default();
        for _ in 0..MAX_EVENTS/2 {
            s.push_event(ev(1, PointerPhase::Down, 0.0, 0.0));
            s.push_event(ev(1, PointerPhase::Up, 0.0, 0.0));
        }
        s.push_event(ev(2, PointerPhase::Down, 0.0, 0.0));
        let (reset, events) = s.drain();
        assert!(reset);
        assert_eq!(events, vec![ev(2, PointerPhase::Down, 0.0, 0.0)]);
        assert!(!s.drain().0);
    }

    #[test]
    fn mouse_does_not_consume_native_touch_slots() {
        let mut s = PointerQueue::default();
        let mouse = PointerEvent { id: u32::MAX, kind: PointerKind::Mouse, phase: PointerPhase::Down, x: 10.0, y: 20.0 };
        s.push_event(mouse);
        s.push_event(ev(1, PointerPhase::Down, 0.0, 0.0));
        s.push_event(ev(2, PointerPhase::Down, 1.0, 1.0));
        let (reset, events) = s.drain();
        assert!(!reset);
        assert_eq!(events.len(), 3);
        assert!(events.iter().any(|e| e.id == u32::MAX && e.kind == PointerKind::Mouse));
        assert!(events.iter().any(|e| e.id == 1));
        assert!(events.iter().any(|e| e.id == 2));
    }
}
