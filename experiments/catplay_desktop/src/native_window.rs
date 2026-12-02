//! Native window sizing/fullscreen for the existing minifb window. Never
//! recreate the window (which would invalidate pointer and inhibitor handles).
use crate::settings::WindowMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowConfig {
    pub mode: WindowMode,
    pub width: u32,
    pub height: u32,
}

impl From<&crate::settings::DesktopSettings> for WindowConfig {
    fn from(s: &crate::settings::DesktopSettings) -> Self {
        Self { mode: s.window_mode, width: s.window_width.clamp(1, 8192), height: s.window_height.clamp(1, 8192) }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{os::raw::{c_long, c_ulong}, ptr};
    use x11_dl::xlib;

    pub(crate) struct NativeWindow {
        x: xlib::Xlib,
        display: *mut xlib::Display,
        window: xlib::Window,
        root: xlib::Window,
        state: xlib::Atom,
        fullscreen: xlib::Atom,
        pending_resize: Option<(u32, u32)>,
        wanted_fullscreen: Option<bool>,
        deadline: std::time::Instant,
        next_poll: std::time::Instant,
    }

    impl NativeWindow {
        /// The caller owns a live X11 window and keeps it alive until drop.
        pub(crate) unsafe fn new(handle: usize) -> Result<Self, String> {
            let x = xlib::Xlib::open().map_err(|e| e.to_string())?;
            let display = unsafe { (x.XOpenDisplay)(ptr::null()) };
            if display.is_null() { return Err("X11 display unavailable".into()); }
            let window = handle as xlib::Window;
            let mut attrs = std::mem::MaybeUninit::<xlib::XWindowAttributes>::uninit();
            if unsafe { (x.XGetWindowAttributes)(display, window, attrs.as_mut_ptr()) } == 0 {
                unsafe { (x.XCloseDisplay)(display); }
                return Err("X11 window unavailable".into());
            }
            let root = unsafe { attrs.assume_init() }.root;
            let state = unsafe { (x.XInternAtom)(display, c"_NET_WM_STATE".as_ptr(), 0) };
            let fullscreen = unsafe { (x.XInternAtom)(display, c"_NET_WM_STATE_FULLSCREEN".as_ptr(), 0) };
            Ok(Self { x, display, window, root, state, fullscreen, pending_resize: None,
                wanted_fullscreen: None, deadline: std::time::Instant::now(), next_poll: std::time::Instant::now() })
        }

        // Bounded EWMH atom list; Xlib exposes format-32 values as native longs.
        fn has_atom(&self, window: xlib::Window, property: xlib::Atom, needle: xlib::Atom) -> Result<bool, String> {
            let (mut actual_type, mut format, mut n, mut remaining) = (0, 0, 0, 0);
            let mut data = ptr::null_mut();
            let status = unsafe { (self.x.XGetWindowProperty)(self.display, window, property, 0, 1024, 0,
                xlib::XA_ATOM, &mut actual_type, &mut format, &mut n, &mut remaining, &mut data) };
            let result = if status != 0 || remaining != 0 {
                Err("X11 window state unavailable".into())
            } else if actual_type == 0 {
                Ok(false)
            } else if actual_type != xlib::XA_ATOM || format != 32 || n > 1024 || (data.is_null() && n != 0) {
                Err("Invalid X11 window state".into())
            } else if n == 0 { Ok(false) }
            else { Ok(unsafe { std::slice::from_raw_parts(data.cast::<c_ulong>(), n as usize) }.contains(&needle)) };
            if !data.is_null() { unsafe { (self.x.XFree)(data.cast()); } }
            result
        }

        pub(crate) fn apply(&mut self, config: WindowConfig) -> Result<(), String> {
            self.pending_resize = None;
            let previous_request = self.wanted_fullscreen.take();
            let wanted = config.mode == WindowMode::Fullscreen;
            let actual = self.has_atom(self.window, self.state, self.fullscreen)?;
            if wanted != actual || previous_request.is_some_and(|previous| previous != wanted) {
                let supported = unsafe { (self.x.XInternAtom)(self.display, c"_NET_SUPPORTED".as_ptr(), 0) };
                if !self.has_atom(self.root, supported, self.fullscreen)? {
                    return Err("X11 window manager does not advertise fullscreen support".into());
                }
                let mut data = xlib::ClientMessageData::new();
                data.set_long(0, c_long::from(wanted));
                data.set_long(1, self.fullscreen as c_long);
                data.set_long(3, 1); // normal application
                let mut event = xlib::XEvent::from(xlib::XClientMessageEvent {
                    type_: xlib::ClientMessage, serial: 0, send_event: 1,
                    display: self.display, window: self.window, message_type: self.state,
                    format: 32, data,
                });
                let sent = unsafe { (self.x.XSendEvent)(self.display, self.root, 0,
                    xlib::SubstructureRedirectMask | xlib::SubstructureNotifyMask, &mut event) };
                if sent == 0 { return Err("X11 fullscreen request failed".into()); }
                unsafe { (self.x.XFlush)(self.display); }
                self.wanted_fullscreen = Some(wanted);
                self.deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                self.next_poll = std::time::Instant::now() + std::time::Duration::from_millis(50);
                if !wanted { self.pending_resize = Some((config.width, config.height)); }
            } else if !wanted {
                self.resize(config.width, config.height);
            }
            Ok(())
        }

        fn resize(&self, width: u32, height: u32) {
            unsafe {
                (self.x.XResizeWindow)(self.display, self.window, width, height);
                (self.x.XFlush)(self.display);
            }
        }

        /// Wait for WM acknowledgement before restoring the windowed size.
        pub(crate) fn poll(&mut self) -> Result<(), String> {
            let Some(wanted) = self.wanted_fullscreen else { return Ok(()); };
            let now = std::time::Instant::now();
            if now < self.next_poll { return Ok(()); }
            self.next_poll = now + std::time::Duration::from_millis(50);
            let actual = match self.has_atom(self.window, self.state, self.fullscreen) {
                Ok(actual) => actual,
                Err(e) => {
                    self.wanted_fullscreen = None;
                    self.pending_resize = None;
                    return Err(e);
                }
            };
            if actual == wanted {
                self.wanted_fullscreen = None;
                if let Some((w,h)) = self.pending_resize.take() { self.resize(w,h); }
            } else if std::time::Instant::now() >= self.deadline {
                self.wanted_fullscreen = None;
                self.pending_resize = None;
                return Err("X11 window manager did not confirm fullscreen request".into());
            }
            Ok(())
        }
    }
    impl Drop for NativeWindow {
        fn drop(&mut self) { unsafe { (self.x.XCloseDisplay)(self.display); } }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
    #[repr(C)]
    struct MonitorInfo { size: u32, monitor: Rect, work: Rect, flags: u32 }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongW(hwnd: isize, index: i32) -> i32;
        fn SetWindowLongW(hwnd: isize, index: i32, value: i32) -> i32;
        fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn GetMenu(hwnd: isize) -> isize;
        fn GetDpiForWindow(hwnd: isize) -> u32;
        fn AdjustWindowRectExForDpi(rect: *mut Rect, style: u32, menu: i32, ex_style: u32, dpi: u32) -> i32;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
        fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
        fn SetLastError(code: u32);
    }

    const STYLE: i32 = -16;
    const EX_STYLE: i32 = -20;
    const OVERLAPPED_WINDOW: u32 = 0x00cf0000;
    const POPUP: u32 = 0x80000000;
    const POSITION_FLAGS: u32 = 0x0004 | 0x0010 | 0x0020; // NOZORDER | NOACTIVATE | FRAMECHANGED

    pub(crate) struct NativeWindow {
        hwnd: isize,
        restore: Option<(i32, Rect)>,
    }

    fn style(hwnd: isize, index: i32) -> Result<i32, String> {
        unsafe {
            SetLastError(0);
            let value = GetWindowLongW(hwnd, index);
            if value == 0 && GetLastError() != 0 { Err("GetWindowLongW failed".into()) } else { Ok(value) }
        }
    }

    fn set_style(hwnd: isize, value: i32) -> Result<(), String> {
        unsafe {
            SetLastError(0);
            if SetWindowLongW(hwnd, STYLE, value) == 0 && GetLastError() != 0 {
                return Err("SetWindowLongW failed".into());
            }
        }
        Ok(())
    }

    fn rect(hwnd: isize) -> Result<Rect, String> {
        let mut r = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut r) } == 0 { return Err("GetWindowRect failed".into()); }
        Ok(r)
    }

    fn place(hwnd: isize, r: Rect) -> Result<(), String> {
        if unsafe { SetWindowPos(hwnd, 0, r.left, r.top, r.right-r.left, r.bottom-r.top, POSITION_FLAGS) } == 0 {
            Err("SetWindowPos failed".into())
        } else { Ok(()) }
    }

    impl NativeWindow {
        /// Caller keeps the existing HWND alive for the controller lifetime.
        pub(crate) unsafe fn new(handle: usize) -> Result<Self, String> {
            let hwnd = handle as isize;
            rect(hwnd)?;
            Ok(Self { hwnd, restore: None })
        }

        pub(crate) fn apply(&mut self, config: WindowConfig) -> Result<(), String> {
            let old = rect(self.hwnd)?;
            let old_style = style(self.hwnd, STYLE)?;
            if config.mode == WindowMode::Fullscreen {
                let monitor = unsafe { MonitorFromWindow(self.hwnd, 2) }; // nearest
                let mut info = MonitorInfo { size: std::mem::size_of::<MonitorInfo>() as u32,
                    monitor: Rect::default(), work: Rect::default(), flags: 0 };
                if monitor == 0 || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
                    return Err("Monitor information unavailable".into());
                }
                let fullscreen_style = ((old_style as u32 & !OVERLAPPED_WINDOW) | POPUP) as i32;
                set_style(self.hwnd, fullscreen_style)?;
                if let Err(e) = place(self.hwnd, info.monitor) {
                    let _ = set_style(self.hwnd, old_style);
                    let _ = place(self.hwnd, old);
                    return Err(e);
                }
                if self.restore.is_none() { self.restore = Some((old_style, old)); }
                return Ok(());
            }
            let (windowed_style, previous) = self.restore.unwrap_or((old_style, old));
            let mut adjusted = Rect { left: 0, top: 0, right: config.width as i32, bottom: config.height as i32 };
            let dpi = unsafe { GetDpiForWindow(self.hwnd) };
            if dpi == 0 || unsafe { AdjustWindowRectExForDpi(&mut adjusted, windowed_style as u32,
                i32::from(GetMenu(self.hwnd) != 0), style(self.hwnd, EX_STYLE)? as u32, dpi) } == 0 {
                return Err("Window client size adjustment failed".into());
            }
            let target = Rect { left: previous.left, top: previous.top,
                right: previous.left + adjusted.right-adjusted.left,
                bottom: previous.top + adjusted.bottom-adjusted.top };
            set_style(self.hwnd, windowed_style)?;
            if let Err(e) = place(self.hwnd, target) {
                let _ = set_style(self.hwnd, old_style);
                let _ = place(self.hwnd, old);
                return Err(e);
            }
            self.restore = None;
            Ok(())
        }

        pub(crate) fn poll(&mut self) -> Result<(), String> { Ok(()) }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::*;
    pub(crate) struct NativeWindow;
    impl NativeWindow {
        pub(crate) unsafe fn new(_: usize) -> Result<Self, String> { Err("Native window controls unsupported".into()) }
        pub(crate) fn apply(&mut self, _: WindowConfig) -> Result<(), String> { Err("Native window controls unsupported".into()) }
        pub(crate) fn poll(&mut self) -> Result<(), String> { Ok(()) }
    }
}

pub(crate) use platform::NativeWindow;
