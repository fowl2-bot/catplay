//! Native window sizing/fullscreen for the existing minifb window. Never
//! recreate the window (which would invalidate pointer and inhibitor handles).
use crate::settings::WindowMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowConfig {
    pub mode: WindowMode,
    pub width: u32,
    pub height: u32,
    pub monitor: Option<String>,
    pub position: Option<(i32,i32)>,
}

impl From<&crate::settings::DesktopSettings> for WindowConfig {
    fn from(s: &crate::settings::DesktopSettings) -> Self {
        Self { mode: s.window_mode, width: s.window_width.clamp(1, 8192), height: s.window_height.clamp(1, 8192), monitor:s.monitor.clone(), position:s.window_position }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
struct Rect { left:i32, top:i32, right:i32, bottom:i32 }

fn fit_window(work:Rect, width:i32, height:i32, position:Option<(i32,i32)>)->Rect {
    let w=width.clamp(1,(work.right-work.left).max(1));
    let h=height.clamp(1,(work.bottom-work.top).max(1));
    let (x,y)=position.unwrap_or((work.left+(work.right-work.left-w)/2,work.top+(work.bottom-work.top-h)/2));
    let left=x.clamp(work.left,(work.right-w).max(work.left));
    let top=y.clamp(work.top,(work.bottom-h).max(work.top));
    Rect{left,top,right:left+w,bottom:top+h}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MonitorChoice { pub id:String, pub label:String }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement { pub origin:(i32,i32), pub size:(u32,u32) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placement_is_clamped_to_visible_work_area_even_on_negative_monitor() {
        let work=Rect{left:-1920,top:0,right:0,bottom:1040};
        assert_eq!(fit_window(work,800,600,Some((-2500,900))),Rect{left:-1920,top:440,right:-1120,bottom:1040});
        assert_eq!(fit_window(work,8000,8000,None),work);
        assert_eq!(fit_window(work,800,600,None),Rect{left:-1360,top:220,right:-560,bottom:820});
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

        pub(crate) fn monitors(&self)->Vec<MonitorChoice>{Vec::new()}
        pub(crate) fn placement(&self)->Option<Placement>{None}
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
    struct MonitorInfo { size: u32, monitor: Rect, work: Rect, flags: u32, device:[u16;32] }
    #[repr(C)]
    struct DisplayDevice { size:u32,name:[u16;32],description:[u16;128],flags:u32,id:[u16;128],key:[u16;128] }
    impl Default for DisplayDevice {fn default()->Self{Self{size:std::mem::size_of::<Self>() as u32,name:[0;32],description:[0;128],flags:0,id:[0;128],key:[0;128]}}}
    struct Monitor {handle:isize,info:MonitorInfo,choice:MonitorChoice}
    fn string(chars:&[u16])->String {
        String::from_utf16_lossy(&chars[..chars.iter().position(|&c|c==0).unwrap_or(chars.len())])
    }
    fn monitor_info(handle:isize)->Option<Monitor> {
        let mut info=MonitorInfo{size:std::mem::size_of::<MonitorInfo>() as u32,monitor:Rect::default(),work:Rect::default(),flags:0,device:[0;32]};
        if handle==0 || unsafe{GetMonitorInfoW(handle,&mut info)}==0{return None;}
        let gdi=string(&info.device);
        let mut child=DisplayDevice::default();
        let mut id=gdi.clone(); let mut name=gdi.clone();
        // Prefer the monitor device interface path (rather than a volatile index).
        if unsafe{EnumDisplayDevicesW(info.device.as_ptr(),0,&mut child,1)}!=0 {
            let mut second=DisplayDevice::default();
            if unsafe{EnumDisplayDevicesW(info.device.as_ptr(),1,&mut second,1)}==0 {
                let interface=string(&child.id);
                if !interface.is_empty(){id=interface;}
                let friendly=string(&child.description);
                if !friendly.is_empty(){name=friendly;}
            }
        }
        let label=format!("{name} {}x{} ({gdi})",info.monitor.right-info.monitor.left,info.monitor.bottom-info.monitor.top);
        Some(Monitor{handle,info,choice:MonitorChoice{id,label}})
    }
    unsafe extern "system" fn enum_monitor(handle:isize,_dc:isize,_rect:*mut Rect,data:isize)->i32 {
        let monitors=unsafe{&mut *(data as *mut Vec<Monitor>)};
        if let Some(m)=monitor_info(handle){monitors.push(m);}
        1
    }
    fn monitors()->Vec<Monitor>{
        let mut items=Vec::<Monitor>::new();
        unsafe{EnumDisplayMonitors(0,std::ptr::null(),Some(enum_monitor),&mut items as *mut _ as isize);}
        items.sort_by_key(|m|(m.info.flags&1==0,m.info.monitor.left,m.info.monitor.top));
        items
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongW(hwnd: isize, index: i32) -> i32;
        fn SetWindowLongW(hwnd: isize, index: i32, value: i32) -> i32;
        fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn GetClientRect(hwnd:isize,rect:*mut Rect)->i32;
        fn IsIconic(hwnd:isize)->i32;
        fn IsZoomed(hwnd:isize)->i32;
        fn MonitorFromRect(rect:*const Rect,flags:u32)->isize;
        fn EnumDisplayMonitors(dc:isize,clip:*const Rect,cb:Option<unsafe extern "system" fn(isize,isize,*mut Rect,isize)->i32>,data:isize)->i32;
        fn EnumDisplayDevicesW(device:*const u16,num:u32,out:*mut DisplayDevice,flags:u32)->i32;
        fn GetMenu(hwnd: isize) -> isize;
        fn GetDpiForWindow(hwnd: isize) -> u32;
        fn AdjustWindowRectExForDpi(rect: *mut Rect, style: u32, menu: i32, ex_style: u32, dpi: u32) -> i32;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
        fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    }
    #[link(name = "shcore")]
    unsafe extern "system" {
        fn GetDpiForMonitor(monitor:isize,kind:i32,x:*mut u32,y:*mut u32)->i32;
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
        applied: Option<WindowConfig>,
        last_monitor_poll:std::time::Instant,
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
            Ok(Self { hwnd, restore: None, applied:None, last_monitor_poll:std::time::Instant::now() })
        }

        pub(crate) fn apply(&mut self, config: WindowConfig) -> Result<(), String> {
            let old = rect(self.hwnd)?;
            let old_style = style(self.hwnd, STYLE)?;
            let prior=self.applied.as_ref();
            let requested_monitor=monitors().into_iter().find(|m|config.monitor.as_ref().is_some_and(|id|id==&m.choice.id));
            let monitor_changed=prior.is_none_or(|p|p.monitor!=config.monitor);
            let position_changed=prior.is_none_or(|p|p.position!=config.position);
            let (windowed_style,previous)=self.restore.unwrap_or((old_style,old));
            let saved_position=if position_changed {config.position} else {None};
            let origin=saved_position.unwrap_or((previous.left,previous.top));
            let probe=Rect{left:origin.0,top:origin.1,right:origin.0.saturating_add(config.width as i32),bottom:origin.1.saturating_add(config.height as i32)};
            let target_monitor=requested_monitor.or_else(||{
                let handle=if saved_position.is_some(){unsafe{MonitorFromRect(&probe,2)}}else{unsafe{MonitorFromWindow(self.hwnd,2)}};
                monitor_info(handle)
            }).ok_or("Monitor information unavailable")?;
            if config.mode == WindowMode::Fullscreen {
                let fullscreen_style = ((old_style as u32 & !OVERLAPPED_WINDOW) | POPUP) as i32;
                set_style(self.hwnd, fullscreen_style)?;
                if let Err(e) = place(self.hwnd, target_monitor.info.monitor) {
                    let _ = set_style(self.hwnd, old_style);
                    let _ = place(self.hwnd, old);
                    return Err(e);
                }
                if self.restore.is_none() { self.restore = Some((old_style, old)); }
                self.applied=Some(config);
                return Ok(());
            }
            let mut adjusted = Rect { left: 0, top: 0, right: config.width as i32, bottom: config.height as i32 };
            let (mut dpi,mut dpi_y)=(0,0);
            if unsafe{GetDpiForMonitor(target_monitor.handle,0,&mut dpi,&mut dpi_y)}!=0 || dpi==0 {
                dpi=unsafe{GetDpiForWindow(self.hwnd)};
            }
            if dpi == 0 || unsafe { AdjustWindowRectExForDpi(&mut adjusted, windowed_style as u32,
                i32::from(GetMenu(self.hwnd) != 0), style(self.hwnd, EX_STYLE)? as u32, dpi) } == 0 {
                return Err("Window client size adjustment failed".into());
            }
            let work=target_monitor.info.work;
            let desired=if monitor_changed && saved_position.is_none() && config.monitor.is_some(){None}else{Some(origin)};
            let target=fit_window(work,adjusted.right-adjusted.left,adjusted.bottom-adjusted.top,desired);
            set_style(self.hwnd, windowed_style)?;
            if let Err(e) = place(self.hwnd, target) {
                let _ = set_style(self.hwnd, old_style);
                let _ = place(self.hwnd, old);
                return Err(e);
            }
            self.restore = None;
            self.applied=Some(config);
            Ok(())
        }

        pub(crate) fn monitors(&self)->Vec<MonitorChoice>{
            monitors().into_iter().map(|m|m.choice).collect()
        }
        pub(crate) fn placement(&self)->Option<Placement>{
            // Do not persist maximized/minimized/fullscreen geometry.
            if self.restore.is_some() || unsafe{IsIconic(self.hwnd)}!=0 || unsafe{IsZoomed(self.hwnd)}!=0{return None;}
            let outer=rect(self.hwnd).ok()?;
            let mut client=Rect::default();
            if unsafe{GetClientRect(self.hwnd,&mut client)}==0{return None;}
            let w=u32::try_from(client.right-client.left).ok()?;
            let h=u32::try_from(client.bottom-client.top).ok()?;
            if !(1..=8192).contains(&w)||!(1..=8192).contains(&h){return None;}
            Some(Placement{origin:(outer.left,outer.top),size:(w,h)})
        }
        pub(crate) fn poll(&mut self) -> Result<(), String> {
            if self.last_monitor_poll.elapsed()<std::time::Duration::from_secs(1){return Ok(());}
            self.last_monitor_poll=std::time::Instant::now();
            let Some(config)=self.applied.as_ref() else{return Ok(());};
            if config.mode!=WindowMode::Fullscreen{return Ok(());}
            let selected=monitors().into_iter().find(|m|config.monitor.as_ref().is_some_and(|id|id==&m.choice.id))
                .or_else(||monitor_info(unsafe{MonitorFromWindow(self.hwnd,2)}));
            if let Some(m)=selected {
                if rect(self.hwnd)?!=m.info.monitor {place(self.hwnd,m.info.monitor)?;}
            }
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::*;
    pub(crate) struct NativeWindow;
    impl NativeWindow {
        pub(crate) unsafe fn new(_: usize) -> Result<Self, String> { Err("Native window controls unsupported".into()) }
        pub(crate) fn apply(&mut self, _: WindowConfig) -> Result<(), String> { Err("Native window controls unsupported".into()) }
        pub(crate) fn monitors(&self)->Vec<MonitorChoice>{Vec::new()}
        pub(crate) fn placement(&self)->Option<Placement>{None}
        pub(crate) fn poll(&mut self) -> Result<(), String> { Ok(()) }
    }
}

pub(crate) use platform::NativeWindow;
