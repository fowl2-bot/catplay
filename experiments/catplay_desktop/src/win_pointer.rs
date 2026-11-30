//! Minimal Windows WM_POINTER capture for minifb-hosted desktop frontend.
//!
//! minifb does not expose native touch/pointer events. This module subclasses
//! the Win32 window procedure to capture WM_POINTER* messages and suppress
//! synthesized mouse events (MI_WP_SIGNATURE) so mouse-as-touch fallback does
//! not double-emit when a real pointer contact is present.
//!
//! Single-touch only. Multitouch must remain gated on negotiated HID/protocol
//! support.

#![allow(non_snake_case, non_camel_case_types, clippy::missing_safety_doc)]

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

type HWND = isize;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type UINT = u32;
type BOOL = i32;
type DWORD = u32;
type LONG_PTR = isize;

const GWLP_WNDPROC: i32 = -4;
const WM_POINTERUPDATE: UINT = 0x0245;
const WM_POINTERDOWN: UINT = 0x0246;
const WM_POINTERUP: UINT = 0x0247;
const WM_POINTERCAPTURECHANGED: UINT = 0x024C;
const WM_POINTERLEAVE: UINT = 0x0249;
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
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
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

extern "system" {
    fn GetPointerInfo(pointerId: u32, pointerInfo: *mut POINTER_INFO) -> BOOL;
    fn SetWindowLongPtrW(hWnd: HWND, nIndex: i32, dwNewLong: LONG_PTR) -> LONG_PTR;
    fn CallWindowProcW(lpPrevWndFunc: WNDPROC, hWnd: HWND, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn GetPropW(hWnd: HWND, lpString: *const u16) -> isize;
    fn SetPropW(hWnd: HWND, lpString: *const u16, hData: isize) -> BOOL;
    fn RemovePropW(hWnd: HWND, lpString: *const u16) -> isize;
    fn GetClientRect(hWnd: HWND, lpRect: *mut RECT) -> BOOL;
    fn ScreenToClient(hWnd: HWND, lpPoint: *mut POINT) -> BOOL;
    fn GetMessageExtraInfo() -> LPARAM;
    fn GetActiveWindow() -> HWND;
}

pub fn active_hwnd() -> HWND {
    unsafe { GetActiveWindow() }
}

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

struct State {
    prev_wndproc: LONG_PTR,
    events: VecDeque<PointerEvent>,
    saw_pointer: bool,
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
        1 => PointerKind::Mouse,
        other => PointerKind::Other(other),
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(mutex) = state(hwnd) else {
        return 0;
    };
    let prev = {
        let Ok(guard) = mutex.lock() else { return 0; };
        guard.prev_wndproc as WNDPROC
    };

    match msg {
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED | WM_POINTERLEAVE => {
            let pointer_id = (wparam & 0xFFFF) as u32;
            let mut info = POINTER_INFO::default();
            if unsafe { GetPointerInfo(pointer_id, &mut info) } != 0 {
                let kind = pointer_kind(info.pointerType);
                let phase = match msg {
                    WM_POINTERDOWN => PointerPhase::Down,
                    WM_POINTERUP => PointerPhase::Up,
                    WM_POINTERCAPTURECHANGED | WM_POINTERLEAVE => PointerPhase::Cancel,
                    _ => PointerPhase::Update,
                };
                // Convert to client coords; ScreenToClient is defensive.
                let mut pt = info.ptPixelLocation;
                unsafe { ScreenToClient(hwnd, &mut pt) };
                let event = PointerEvent {
                    id: pointer_id,
                    kind,
                    phase,
                    x: f64::from(pt.x),
                    y: f64::from(pt.y),
                };
                if let Ok(mut guard) = mutex.lock() {
                    guard.saw_pointer = true;
                    // Keep bounded; drop oldest if frontend stalls.
                    if guard.events.len() > 256 {
                        guard.events.pop_front();
                    }
                    guard.events.push_back(event);
                }
            }
            // Let minifb/DefWindowProc also process; we only observe.
        }
        0x0200..=0x020E => {
            // Suppress synthesized mouse from touch/pen to avoid double input.
            let extra = unsafe { GetMessageExtraInfo() } as usize;
            if extra & MI_WP_SIGNATURE_MASK == MI_WP_SIGNATURE {
                return 0;
            }
        }
        _ => {}
    }

    unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
}

pub struct Capture {
    hwnd: HWND,
    state: &'static Mutex<State>,
}

impl Capture {
    /// Installs a WndProc subclass on `hwnd`. Call on the window thread.
    pub unsafe fn install(hwnd: HWND) -> Option<Self> {
        if hwnd == 0 {
            return None;
        }
        let boxed = Box::new(Mutex::new(State {
            prev_wndproc: 0,
            events: VecDeque::new(),
            saw_pointer: false,
        }));
        let ptr = Box::into_raw(boxed);
        if unsafe { SetPropW(hwnd, PROP.as_ptr(), ptr as isize) } == 0 {
            drop(unsafe { Box::from_raw(ptr) });
            return None;
        }
        let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wndproc as usize as LONG_PTR) };
        if prev == 0 {
            unsafe { RemovePropW(hwnd, PROP.as_ptr()) };
            drop(unsafe { Box::from_raw(ptr) });
            return None;
        }
        let state = unsafe { &*ptr };
        if let Ok(mut guard) = state.lock() {
            guard.prev_wndproc = prev;
        }
        Some(Self { hwnd, state })
    }

    pub fn drain(&self) -> Vec<PointerEvent> {
        let Ok(mut guard) = self.state.lock() else { return Vec::new() };
        guard.events.drain(..).collect()
    }

    pub fn saw_pointer(&self) -> bool {
        self.state.lock().map(|g| g.saw_pointer).unwrap_or(false)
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
