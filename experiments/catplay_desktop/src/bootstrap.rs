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

/// Returns the process-wide shutdown flag, creating it if needed.
pub fn shutdown_flag() -> Arc<AtomicBool> {
    SHUTDOWN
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
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::sync::Once;

    static INSTALL: Once = Once::new();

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
        let mut result = Ok(());
        INSTALL.call_once(|| unsafe {
            for sig in [SIGINT, SIGTERM] {
                if signal(sig, handler as *const () as usize) == SIG_ERR {
                    result = Err(io::Error::last_os_error());
                    return;
                }
            }
        });
        result
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::sync::Once;

    static INSTALL: Once = Once::new();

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
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
                super::request_shutdown();
                TRUE
            }
            _ => 0,
        }
    }

    pub fn install() -> io::Result<()> {
        let mut result = Ok(());
        INSTALL.call_once(|| unsafe {
            if SetConsoleCtrlHandler(Some(handler), TRUE) == 0 {
                result = Err(io::Error::last_os_error());
            }
        });
        result
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    pub fn install() -> std::io::Result<()> {
        Ok(())
    }
}
