//! Optional write of the phone's time to the Linux system clock. Off unless `CATPLAY_SYNC_OS_CLOCK=1`.

use std::{
    ffi::OsStr,
    io,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// Seam that keeps tests away from the host clock.
pub(crate) trait OsClock: Send + Sync {
    fn set_utc(&self, utc: SystemTime) -> io::Result<()>;
}

/// Needs `CAP_SYS_TIME`.
struct SystemOsClock;

impl OsClock for SystemOsClock {
    fn set_utc(&self, utc: SystemTime) -> io::Result<()> {
        let since_epoch = utc.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
        // SAFETY: timespec is plain data for which all-zero is valid; some targets add padding fields.
        let mut time: libc::timespec = unsafe { std::mem::zeroed() };
        time.tv_sec = since_epoch.as_secs().try_into().map_err(io::Error::other)?;
        time.tv_nsec = since_epoch.subsec_nanos() as _;
        // SAFETY: `time` is a valid timespec that outlives the call.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// `None` unless `flag`, the value of `CATPLAY_SYNC_OS_CLOCK`, is exactly `1`.
pub(crate) fn opted_in(flag: Option<&OsStr>, clock: Arc<dyn OsClock>) -> Option<Arc<dyn OsClock>> {
    flag.is_some_and(|value| value == "1").then_some(clock)
}

pub(crate) fn from_env() -> Option<Arc<dyn OsClock>> {
    opted_in(std::env::var_os("CATPLAY_SYNC_OS_CLOCK").as_deref(), Arc::new(SystemOsClock))
}
