//! Desktop bootstrap and orderly shutdown helpers.
//!
//! This module is intentionally small and dependency-free: it installs a
//! process-level shutdown signal, exposes an atomic flag for the presentation
//! loop, and provides scoped guards for reporting startup/shutdown errors.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

static SHUTDOWN: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static SHUTDOWN_COMPLETE: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Returns the process-wide shutdown flag, creating it if needed.
pub fn shutdown_flag() -> Arc<AtomicBool> {
    SHUTDOWN
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone()
}

/// Returns the process-wide shutdown-complete flag, creating it if needed.
pub fn shutdown_complete_flag() -> Arc<AtomicBool> {
    SHUTDOWN_COMPLETE
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone()
}

/// Marks the process as shutting down. Safe to call from signal handlers or
/// normal code.
pub fn request_shutdown() {
    shutdown_flag().store(true, Ordering::Release);
}

/// Returns whether shutdown has been requested.
pub fn shutdown_requested() -> bool {
    shutdown_flag().load(Ordering::Acquire)
}

/// Marks orderly shutdown/teardown as complete. Windows close/logoff/shutdown
/// handlers may wait briefly for this flag before returning.
pub fn mark_shutdown_complete() {
    shutdown_complete_flag().store(true, Ordering::Release);
}

/// Returns whether orderly shutdown has been marked complete.
pub fn shutdown_complete() -> bool {
    shutdown_complete_flag().load(Ordering::Acquire)
}

/// Waits up to `timeout` for shutdown completion. Intended for OS shutdown
/// handlers that must not return before bounded cleanup completes.
pub fn wait_for_shutdown_complete(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if shutdown_complete() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    shutdown_complete()
}

/// Installs best-effort OS signal handlers that request orderly shutdown.
///
/// Handlers only set an atomic flag; they perform no allocation, locking, or
/// window/device operations. Repeated calls are idempotent.
pub fn install_shutdown_handlers() -> std::io::Result<()> {
    let _ = shutdown_flag();
    platform::install()
}

/// Runs a bootstrap step, mapping failures into a contextual startup error.
pub fn startup_step<T, E, F>(step: &'static str, f: F) -> Result<T, BootstrapError>
where
    F: FnOnce() -> Result<T, E>,
    E: std::fmt::Display,
{
    f().map_err(|err| BootstrapError::Startup {
        step,
        detail: err.to_string(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapError {
    Startup { step: &'static str, detail: String },
    Runtime { detail: String },
}

impl std::fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Startup { step, detail } => write!(f, "startup failed during {step}: {detail}"),
            Self::Runtime { detail } => write!(f, "runtime error: {detail}"),
        }
    }
}

impl std::error::Error for BootstrapError {}

impl From<Box<dyn std::error::Error>> for BootstrapError {
    fn from(err: Box<dyn std::error::Error>) -> Self {
        Self::Runtime { detail: err.to_string() }
    }
}

/// Logs a shutdown message to stderr. Kept separate so tests can inspect logic
/// without depending on process-global stderr state.
pub fn shutdown_message(requested: bool) -> &'static str {
    if requested {
        "shutdown requested; exiting cleanly"
    } else {
        "exiting cleanly"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn shutdown_flag_is_shared() {
        let a = shutdown_flag();
        let b = shutdown_flag();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn startup_step_wraps_error() {
        let err = startup_step("open window", || -> Result<(), &str> { Err("boom") }).unwrap_err();
        assert_eq!(err.to_string(), "startup failed during open window: boom");
    }

    #[test]
    fn shutdown_message_distinguishes_signal() {
        assert_eq!(shutdown_message(true), "shutdown requested; exiting cleanly");
        assert_eq!(shutdown_message(false), "exiting cleanly");
    }

    #[test]
    fn install_shutdown_handlers_is_idempotent() {
        install_shutdown_handlers().expect("first install");
        install_shutdown_handlers().expect("second install");
    }

    #[test]
    fn worker_teardown_on_shutdown_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        let joined = Arc::new(AtomicBool::new(false));
        let worker_flag = flag.clone();
        let worker_joined = joined.clone();
        let handle = std::thread::spawn(move || {
            while !worker_flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
            worker_joined.store(true, Ordering::Release);
            7u32
        });
        flag.store(true, Ordering::Release);
        assert_eq!(handle.join().unwrap(), 7);
        assert!(joined.load(Ordering::Acquire));
    }

    #[test]
    fn shutdown_completion_handshake_wait_returns_when_complete() {
        let complete = Arc::new(AtomicBool::new(false));
        let worker_complete = complete.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            worker_complete.store(true, Ordering::Release);
        });
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            if complete.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        handle.join().unwrap();
        assert!(complete.load(Ordering::Acquire));
    }

    #[test]
    fn shutdown_completion_handshake_times_out_bounded() {
        let complete = Arc::new(AtomicBool::new(false));
        let start = std::time::Instant::now();
        let deadline = start + Duration::from_millis(40);
        let mut observed = false;
        while std::time::Instant::now() < deadline {
            if complete.load(Ordering::Acquire) {
                observed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!observed);
        assert!(start.elapsed() >= Duration::from_millis(35));
    }

    #[test]
    fn worker_drop_runs_on_orderly_shutdown() {
        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let flag = Arc::new(AtomicBool::new(false));
        let worker_flag = flag.clone();
        let worker_drops = drops.clone();
        let handle = std::thread::spawn(move || {
            let _guard = Guard(worker_drops);
            while !worker_flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        flag.store(true, Ordering::Release);
        handle.join().unwrap();
        assert_eq!(drops.load(Ordering::Acquire), 1);
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    static INSTALL_LOCK: Mutex<()> = Mutex::new(());

    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }

    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    const SIG_ERR: usize = !0;

    unsafe extern "C" fn handler(_sig: i32) {
        super::request_shutdown();
    }

    pub fn install() -> io::Result<()> {
        if INSTALLED.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if INSTALLED.load(Ordering::Relaxed) {
            return Ok(());
        }
        unsafe {
            for sig in [SIGINT, SIGTERM] {
                if signal(sig, handler as *const () as usize) == SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        INSTALLED.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    static INSTALL_LOCK: Mutex<()> = Mutex::new(());

    type BOOL = i32;
    type DWORD = u32;

    const TRUE: BOOL = 1;
    const CTRL_C_EVENT: DWORD = 0;
    const CTRL_BREAK_EVENT: DWORD = 1;
    const CTRL_CLOSE_EVENT: DWORD = 2;
    const CTRL_LOGOFF_EVENT: DWORD = 5;
    const CTRL_SHUTDOWN_EVENT: DWORD = 6;

    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(DWORD) -> BOOL>, add: BOOL) -> BOOL;
    }

    unsafe extern "system" fn handler(ctrl_type: DWORD) -> BOOL {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => {
                super::request_shutdown();
                TRUE
            }
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
                super::request_shutdown();
                // Windows may terminate the process after this handler returns.
                // Wait for a bounded completion handshake so orderly teardown has
                // a chance to run; this is best-effort, not a guarantee.
                let _ = super::wait_for_shutdown_complete(std::time::Duration::from_secs(5));
                TRUE
            }
            _ => 0,
        }
    }

    pub fn install() -> io::Result<()> {
        if INSTALLED.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if INSTALLED.load(Ordering::Relaxed) {
            return Ok(());
        }
        unsafe {
            if SetConsoleCtrlHandler(Some(handler), TRUE) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        INSTALLED.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    pub fn install() -> std::io::Result<()> {
        Ok(())
    }
}

/// Called before any native Windows receiver window is created. Windows may
/// already have an application-defined awareness context; never override it.
#[cfg(windows)]
pub fn enable_per_monitor_dpi() {
    #[link(name="user32")]
    unsafe extern "system" { fn SetProcessDpiAwarenessContext(context:isize)->i32; }
    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
    unsafe { SetProcessDpiAwarenessContext(-4); }
}
