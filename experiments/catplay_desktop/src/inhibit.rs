//! Display idle/screen blanking inhibition for active projection.
//!
//! The inhibitor is app-owned: it is held only while projection is active and
//! released on disconnect, window close, errors, and shutdown. Backends must
//! restore normal idle/lock policy on release and must not make persistent
//! system changes. Platform calls are isolated behind [`IdleInhibitorBackend`]
//! so tests can inject a mock without touching the desktop session.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Backend that performs platform-specific idle inhibition.
///
/// Implementations must be idempotent where practical: `acquire` may be called
/// again after `release`, and `release` may be called when not held.
pub trait IdleInhibitorBackend: Send + Sync + fmt::Debug {
    /// Acquire inhibition. Returns an opaque handle description for logs/tests;
    /// it must not contain secrets.
    fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>>;
    /// Release inhibition previously acquired by this backend.
    fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>>;
    /// Optional X11/Wayland window hint for window-scoped inhibitors.
    fn set_window_hint(&self, _title: &str, _window_id: Option<&str>) {}
}

/// App-owned inhibition state. The guard holds inhibition while active and
/// releases on drop.
#[derive(Debug)]
pub struct DisplayInhibitor<B: IdleInhibitorBackend + ?Sized> {
    backend: Arc<B>,
    active: AtomicBool,
    desired: AtomicBool,
    /// Last non-secret backend status, for diagnostics/tests.
    last_status: std::sync::Mutex<String>,
}

impl<B: IdleInhibitorBackend + ?Sized> DisplayInhibitor<B> {
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            active: AtomicBool::new(false),
            desired: AtomicBool::new(false),
            last_status: std::sync::Mutex::new("idle".to_string()),
        }
    }

    /// Ensure inhibition matches `active_projection`.
    ///
    /// Acquires when active projection starts, releases when it stops. Errors
    /// are reported but do not panic; callers should keep running. Acquire is
    /// retried only on state transitions to avoid per-frame log spam.
    pub fn sync(&self, active_projection: bool) -> Result<(), Box<dyn Error + Send + Sync>> {
        let currently_active = self.active.load(Ordering::Acquire);
        let previously_desired = self.desired.swap(active_projection, Ordering::AcqRel);
        if active_projection == currently_active {
            return Ok(());
        }
        if active_projection {
            if previously_desired && !currently_active {
                // Already attempted acquire for this active period and failed.
                return Ok(());
            }
            match self.backend.acquire() {
                Ok(status) => {
                    self.active.store(true, Ordering::Release);
                    *self.last_status.lock().unwrap() = status;
                }
                Err(err) => {
                    *self.last_status.lock().unwrap() = format!("acquire-failed: {err}");
                    return Err(err);
                }
            }
        } else {
            self.backend.release()?;
            self.active.store(false, Ordering::Release);
            *self.last_status.lock().unwrap() = "released".to_string();
        }
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn last_status(&self) -> String {
        self.last_status.lock().unwrap().clone()
    }

    pub fn set_window_hint(&self, title: &str, window_id: Option<&str>) {
        self.backend.set_window_hint(title, window_id);
    }

    /// Best-effort release. Used by drop/shutdown paths.
    pub fn release_if_active(&self) {
        self.desired.store(false, Ordering::Release);
        if self.active.swap(false, Ordering::AcqRel) {
            if let Err(err) = self.backend.release() {
                eprintln!("display inhibitor release failed: {err}");
                *self.last_status.lock().unwrap() = format!("release-failed: {err}");
            } else {
                *self.last_status.lock().unwrap() = "released".to_string();
            }
        }
    }
}

impl<B: IdleInhibitorBackend + ?Sized> Drop for DisplayInhibitor<B> {
    fn drop(&mut self) {
        self.release_if_active();
    }
}

/// No-op backend for tests or platforms where inhibition is unavailable.
#[derive(Debug, Default)]
pub struct NoopInhibitor {
    pub acquired: AtomicBool,
}

impl IdleInhibitorBackend for NoopInhibitor {
    fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
        self.acquired.store(true, Ordering::Release);
        Ok("noop-acquired".to_string())
    }

    fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.acquired.store(false, Ordering::Release);
        Ok(())
    }
}

/// Mock backend that records calls and can inject failures.
#[derive(Debug, Default)]
pub struct MockInhibitor {
    pub acquire_calls: std::sync::atomic::AtomicUsize,
    pub release_calls: std::sync::atomic::AtomicUsize,
    pub held: AtomicBool,
    pub fail_acquire: AtomicBool,
    pub fail_release: AtomicBool,
}

impl IdleInhibitorBackend for MockInhibitor {
    fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
        self.acquire_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_acquire.load(Ordering::Acquire) {
            return Err("mock acquire failure".into());
        }
        self.held.store(true, Ordering::Release);
        Ok("mock-acquired".to_string())
    }

    fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.release_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_release.load(Ordering::Acquire) {
            return Err("mock release failure".into());
        }
        self.held.store(false, Ordering::Release);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::IdleInhibitorBackend;
    use std::error::Error;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;

    /// Linux inhibition using desktop-standard D-Bus ScreenSaver inhibit and,
    /// when an X11 window id is available, xdg-screensaver suspend/resume.
    ///
    /// The D-Bus inhibitor is held by a persistent helper child process because
    /// the ScreenSaver inhibit cookie is tied to the D-Bus connection lifetime.
    /// The helper is killed on release; no persistent system settings are changed.
    #[derive(Debug)]
    pub struct LinuxInhibitor {
        app_name: String,
        reason: String,
        window_title: Mutex<Option<String>>,
        window_id: Mutex<Option<String>>,
        dbus_child: Mutex<Option<Child>>,
        xdg_suspended: Mutex<bool>,
    }

    impl LinuxInhibitor {
        pub fn new(app_name: impl Into<String>, reason: impl Into<String>) -> Self {
            Self {
                app_name: app_name.into(),
                reason: reason.into(),
                window_title: Mutex::new(None),
                window_id: Mutex::new(None),
                dbus_child: Mutex::new(None),
                xdg_suspended: Mutex::new(false),
            }
        }

        /// Set an X11 window id (decimal or 0x...) for xdg-screensaver suspend.
        pub fn set_window_id(&self, window_id: Option<String>) {
            *self.window_id.lock().unwrap() = window_id.filter(|s| !s.is_empty());
        }

        /// Best-effort hint for locating an X11 window when no explicit id is set.
        pub fn set_window_title(&self, title: Option<String>) {
            *self.window_title.lock().unwrap() = title.filter(|s| !s.is_empty());
        }

        fn spawn_dbus_inhibit(&self) -> Result<Child, Box<dyn Error + Send + Sync>> {
            // Embedded Python helper uses stdlib only and holds the D-Bus session
            // connection open until stdin closes/EOF or process is killed.
            // It talks the minimal D-Bus wire protocol needed for EXTERNAL auth,
            // Hello, and org.freedesktop.ScreenSaver.Inhibit.
            let script = r#"
import os, socket, sys, struct
addr = os.environ.get('DBUS_SESSION_BUS_ADDRESS', '')
path = None
for part in addr.split(','):
    part = part.strip()
    if part.startswith('unix:path='):
        path = part[len('unix:path='):]
        break
    if part.startswith('unix:abstract='):
        # abstract namespace not used here
        pass
if not path:
    sys.stderr.write('no-dbus-session\n')
    sys.exit(2)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(path)
# EXTERNAL auth with hex uid
uid = str(os.getuid()).encode().hex().encode()
s.sendall(b'\0AUTH EXTERNAL ' + uid + b'\r\n')
resp = s.recv(4096)
if b'OK' not in resp:
    sys.stderr.write('dbus-auth-failed\n')
    sys.exit(3)
s.sendall(b'BEGIN\r\n')
def pad_to(n, alignment):
    return (alignment - (n % alignment)) % alignment
def align(b, n):
    b.extend(b'\0' * pad_to(len(b), n))
def header(msg_type, serial, fields, body):
    # little-endian fixed header: 'l', type, flags, version, body_len, serial
    hdr = bytearray(struct.pack('<BBBBII', ord('l'), msg_type, 0, 1, len(body), serial))
    # fields array: length u32 then elements, each struct byte + variant
    arr = bytearray()
    for code, sig, val in fields:
        align(arr, 8)
        arr.append(code)
        arr.append(1) # variant sig length
        arr.extend(sig.encode() + b'\0')
        if sig == 'o':
            align(arr, 4)
            arr.extend(struct.pack('<I', len(val)) + val.encode() + b'\0')
        elif sig == 's':
            align(arr, 4)
            arr.extend(struct.pack('<I', len(val)) + val.encode() + b'\0')
        elif sig == 'u':
            align(arr, 4)
            arr.extend(struct.pack('<I', val))
        else:
            raise RuntimeError('bad sig')
    hdr.extend(struct.pack('<I', len(arr)))
    hdr.extend(arr)
    hdr.extend(b'\0' * pad_to(len(hdr), 8))
    hdr.extend(body)
    return bytes(hdr)
serial = 1
# Hello
hello_body = b''
hello = header(1, serial, [
    (1, 'o', '/org/freedesktop/DBus'),
    (2, 's', 'org.freedesktop.DBus'),
    (3, 's', 'Hello'),
    (6, 's', 'org.freedesktop.DBus'),
], hello_body)
s.sendall(hello)
serial += 1
s.recv(4096) # ignore hello reply details; connection is now named
# Inhibit
app = sys.argv[1]
reason = sys.argv[2]
body = bytearray()
for val in (app, reason):
    align(body, 4)
    enc = val.encode('utf-8')
    body.extend(struct.pack('<I', len(enc)) + enc + b'\0')
msg = header(1, serial, [
    (1, 'o', '/org/freedesktop/ScreenSaver'),
    (2, 's', 'org.freedesktop.ScreenSaver'),
    (3, 's', 'Inhibit'),
    (6, 's', 'org.freedesktop.ScreenSaver'),
    (8, 's', 'ss'),
], bytes(body))
s.sendall(msg)
# Read reply (best effort, small). Cookie is u32 in reply body.
s.settimeout(5.0)
try:
    data = s.recv(4096)
except Exception:
    data = b''
cookie = None
if len(data) >= 16 and data[1] in (2,3):
    # parse body length at 4..8, serial 8..12, header fields len at 12..16
    body_len = struct.unpack('<I', data[4:8])[0]
    arr_len = struct.unpack('<I', data[12:16])[0]
    hdr_end = 16 + arr_len
    hdr_end += pad_to(hdr_end, 8)
    if len(data) >= hdr_end + 4:
        cookie = struct.unpack('<I', data[hdr_end:hdr_end+4])[0]
if cookie is None:
    sys.stderr.write('dbus-inhibit-no-cookie\n')
    sys.exit(4)
sys.stdout.write('cookie=%s\n' % cookie)
sys.stdout.flush()
# Hold connection until stdin closes.
try:
    sys.stdin.read()
except Exception:
    pass
"#;
            let mut cmd = Command::new("python3");
            cmd.arg("-c")
                .arg(script)
                .arg(&self.app_name)
                .arg(&self.reason)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("spawn dbus inhibitor helper: {e}"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "dbus inhibitor helper stdout unavailable".to_string())?;
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            // Wait for cookie line or early exit.
            let read = reader
                .read_line(&mut line)
                .map_err(|e| format!("read dbus inhibitor cookie: {e}"))?;
            if read == 0 || !line.contains("cookie=") {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    use std::io::Read;
                    let _ = err.read_to_string(&mut stderr);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("dbus inhibitor not acquired: {stderr}").into());
            }
            // Keep stdout reader alive? No, we took stdout; dropping reader is fine after line read.
            // The child keeps running holding the D-Bus connection.
            // Reattach stderr is not needed; drop it to avoid blocking.
            drop(reader);
            // We intentionally leak child's stdout handle ownership by dropping it? we already took it.
            Ok(child)
        }

        fn resolve_window_id(&self) -> Option<String> {
            if let Some(id) = self.window_id.lock().unwrap().clone() {
                return Some(id);
            }
            let title = self.window_title.lock().unwrap().clone()?;
            // Best-effort X11 lookup; no persistent changes. Ignore failures.
            let out = Command::new("xdotool")
                .arg("search")
                .arg("--name")
                .arg("--onlyvisible")
                .arg(&title)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            let id = text.lines().next()?.trim();
            if id.is_empty() { None } else { Some(id.to_string()) }
        }

        fn xdg_suspend(&self) -> Result<bool, Box<dyn Error + Send + Sync>> {
            let Some(window_id) = self.resolve_window_id() else {
                return Ok(false);
            };
            let status = Command::new("xdg-screensaver")
                .arg("suspend")
                .arg(&window_id)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match status {
                Ok(s) if s.success() => {
                    *self.xdg_suspended.lock().unwrap() = true;
                    // Remember resolved id for resume.
                    *self.window_id.lock().unwrap() = Some(window_id);
                    Ok(true)
                }
                Ok(_) => Ok(false),
                Err(_) => Ok(false), // xdg-screensaver not present; non-fatal
            }
        }

        fn xdg_resume(&self) {
            let window_id = self.window_id.lock().unwrap().clone();
            let mut suspended = self.xdg_suspended.lock().unwrap();
            if !*suspended {
                return;
            }
            if let Some(window_id) = window_id {
                let _ = Command::new("xdg-screensaver")
                    .arg("resume")
                    .arg(&window_id)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            *suspended = false;
        }

        fn stop_dbus_child(&self) {
            let mut guard = self.dbus_child.lock().unwrap();
            if let Some(mut child) = guard.take() {
                // Closing stdin would be nice, but we piped it and kept handle in child.
                // Kill is reliable; helper holds no persistent state.
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for LinuxInhibitor {
        fn drop(&mut self) {
            self.xdg_resume();
            self.stop_dbus_child();
        }
    }

    impl IdleInhibitorBackend for LinuxInhibitor {
        fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
            // Idempotent at backend level: clear any prior state before acquiring.
            self.xdg_resume();
            self.stop_dbus_child();
            let mut status = Vec::new();
            match self.spawn_dbus_inhibit() {
                Ok(child) => {
                    *self.dbus_child.lock().unwrap() = Some(child);
                    status.push("dbus-screensaver");
                }
                Err(err) => {
                    // Do not fail hard if D-Bus is unavailable; try xdg-screensaver.
                    status.push("dbus-unavailable");
                    eprintln!("display inhibitor dbus acquire failed: {err}");
                }
            }
            match self.xdg_suspend() {
                Ok(true) => status.push("xdg-screensaver"),
                Ok(false) => {}
                Err(err) => eprintln!("display inhibitor xdg suspend failed: {err}"),
            }
            if status.is_empty() || status == ["dbus-unavailable"] {
                // If neither mechanism worked, report error so caller knows.
                if status == ["dbus-unavailable"] {
                    return Err("no linux idle inhibitor available".into());
                }
            }
            Ok(status.join("+"))
        }

        fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
            self.xdg_resume();
            self.stop_dbus_child();
            Ok(())
        }

        fn set_window_hint(&self, title: &str, window_id: Option<&str>) {
            self.set_window_title(Some(title.to_string()));
            if let Some(id) = window_id {
                self.set_window_id(Some(id.to_string()));
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub mod windows {
    use super::IdleInhibitorBackend;
    use std::error::Error;
    use std::sync::atomic::{AtomicBool, Ordering};

    type ExecutionState = u32;
    const ES_CONTINUOUS: ExecutionState = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: ExecutionState = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: ExecutionState = 0x0000_0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: ExecutionState) -> ExecutionState;
    }

    /// Windows inhibition using SetThreadExecutionState.
    ///
    /// This is app-owned and process-scoped; releasing restores normal idle
    /// behavior by clearing the display/system required flags while keeping
    /// ES_CONTINUOUS.
    #[derive(Debug, Default)]
    pub struct WindowsInhibitor {
        held: AtomicBool,
    }

    impl WindowsInhibitor {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl IdleInhibitorBackend for WindowsInhibitor {
        fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
            let flags = ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED;
            let prev = unsafe { SetThreadExecutionState(flags) };
            if prev == 0 {
                return Err("SetThreadExecutionState(acquire) failed".into());
            }
            self.held.store(true, Ordering::Release);
            Ok("windows-execution-state".to_string())
        }

        fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            self.held.store(false, Ordering::Release);
            if prev == 0 {
                return Err("SetThreadExecutionState(release) failed".into());
            }
            Ok(())
        }
    }

    impl Drop for WindowsInhibitor {
        fn drop(&mut self) {
            if self.held.load(Ordering::Acquire) {
                unsafe {
                    let _ = SetThreadExecutionState(ES_CONTINUOUS);
                }
                self.held.store(false, Ordering::Release);
            }
        }
    }
}

/// Create the default platform inhibitor backend.
///
/// Returns `None` when no platform backend is compiled in.
pub fn default_backend(app_name: &str, reason: &str) -> Option<Arc<dyn IdleInhibitorBackend>> {
    #[cfg(target_os = "linux")]
    {
        return Some(Arc::new(linux::LinuxInhibitor::new(app_name, reason)));
    }
    #[cfg(target_os = "windows")]
    {
        return Some(Arc::new(windows::WindowsInhibitor::new()));
    }
    #[allow(unreachable_code)]
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn sync_acquires_and_releases_on_projection_changes() {
        let mock = Arc::new(MockInhibitor::default());
        let inhibitor = DisplayInhibitor::new(mock.clone());
        inhibitor.sync(true).unwrap();
        assert!(inhibitor.is_active());
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1);
        assert!(mock.held.load(Ordering::Acquire));
        inhibitor.sync(true).unwrap();
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1, "idempotent while active");
        inhibitor.sync(false).unwrap();
        assert!(!inhibitor.is_active());
        assert_eq!(mock.release_calls.load(Ordering::Acquire), 1);
        assert!(!mock.held.load(Ordering::Acquire));
    }

    #[test]
    fn trait_object_backend_matches_presentation_contract() {
        let mock = Arc::new(MockInhibitor::default());
        let backend: Option<Arc<dyn IdleInhibitorBackend>> = Some(mock.clone());
        let inhibitor = backend.map(DisplayInhibitor::new).unwrap();
        inhibitor.sync(true).unwrap();
        assert!(mock.held.load(Ordering::Acquire));
        drop(inhibitor);
        assert!(!mock.held.load(Ordering::Acquire));
    }

    #[test]
    fn drop_releases_active_inhibition() {
        let mock = Arc::new(MockInhibitor::default());
        {
            let inhibitor = DisplayInhibitor::new(mock.clone());
            inhibitor.sync(true).unwrap();
            assert!(mock.held.load(Ordering::Acquire));
        }
        assert_eq!(mock.release_calls.load(Ordering::Acquire), 1);
        assert!(!mock.held.load(Ordering::Acquire));
    }

    #[test]
    fn acquire_failure_does_not_mark_active() {
        let mock = Arc::new(MockInhibitor::default());
        mock.fail_acquire.store(true, Ordering::Release);
        let inhibitor = DisplayInhibitor::new(mock.clone());
        let err = inhibitor.sync(true).unwrap_err();
        assert!(err.to_string().contains("mock acquire failure"));
        assert!(!inhibitor.is_active());
        assert!(!mock.held.load(Ordering::Acquire));
    }

    #[test]
    fn release_failure_reports_but_clears_active_on_drop() {
        let mock = Arc::new(MockInhibitor::default());
        let inhibitor = DisplayInhibitor::new(mock.clone());
        inhibitor.sync(true).unwrap();
        mock.fail_release.store(true, Ordering::Release);
        inhibitor.release_if_active();
        assert!(!inhibitor.is_active());
        assert_eq!(mock.release_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn failed_acquire_retries_only_on_state_transition() {
        let mock = Arc::new(MockInhibitor::default());
        mock.fail_acquire.store(true, Ordering::Release);
        let inhibitor = DisplayInhibitor::new(mock.clone());
        assert!(inhibitor.sync(true).is_err());
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1);
        // Same active period: no retry spam.
        assert!(inhibitor.sync(true).is_ok());
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1);
        // Projection ends then starts again: retry.
        inhibitor.sync(false).unwrap();
        mock.fail_acquire.store(false, Ordering::Release);
        inhibitor.sync(true).unwrap();
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 2);
        assert!(inhibitor.is_active());
    }

    #[test]
    fn default_backend_is_some_on_supported_platforms() {
        let backend = default_backend("catplay", "test");
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        assert!(backend.is_some());
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        assert!(backend.is_none());
    }
}
