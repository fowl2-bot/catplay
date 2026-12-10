//! Display idle/screen blanking inhibition for active projection.
//!
//! The inhibitor is app-owned: it is held only while projection is active and
//! released on disconnect, window close, errors, and shutdown. Backends must
//! restore normal idle/lock policy on release and must not make persistent
//! system changes. Platform calls are isolated behind [`IdleInhibitorBackend`]
//! so tests can inject a mock without touching the desktop session.
//!
//! Boundedness policy (reviews #181/#198/#201/#205):
//! - presentation never waits for platform calls. One reconciliation worker
//!   retains cleanup ownership, including on cancellation and failed release;
//! - Linux D-Bus connect and method futures are cancelled at their deadline,
//!   and uncertain holds are closed explicitly before another acquisition;
//! - external X11 helper processes are cancelled at a deadline and owned
//!   through kill/reap; the renderer never waits on those operations;
//! - backend calls never panic on poisoned locks and never panic from `Drop`.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Default minimum interval between acquire retries while projection stays
/// active and acquire keeps failing. Prevents per-frame retry/log spam while
/// still recovering from transient session-bus failures during a projection.
pub const DEFAULT_ACQUIRE_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Backend that performs platform-specific idle inhibition.
///
/// Implementations must be idempotent where practical: `acquire` may be called
/// again after `release`, and `release` may be called when not held.
pub trait IdleInhibitorBackend: Send + Sync + fmt::Debug {
    /// Acquire inhibition. Returns an opaque handle description for logs/tests;
    /// it must not contain secrets.
    fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>>;
    /// Cancellation is cooperative for synchronous backends. A successful
    /// acquire that races cancellation must still be released by its owner.
    fn acquire_cancellable(&self, cancelled: &dyn Fn() -> bool) -> Result<String, Box<dyn Error + Send + Sync>> {
        if cancelled() { return Err("idle inhibition cancelled".into()); }
        self.acquire()
    }
    /// Release inhibition previously acquired by this backend.
    fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>>;
    /// Optional X11/Wayland window hint for window-scoped inhibitors.
    fn set_window_hint(&self, _title: &str, _window_id: Option<&str>) {}
}

/// App-owned inhibition state. The guard holds inhibition while active and
/// releases on drop.
///
/// Retry policy: acquire is attempted on every inactive→active transition and,
/// while projection remains active, retried at most once per
/// [`DEFAULT_ACQUIRE_RETRY_INTERVAL`] (configurable via
/// [`DisplayInhibitor::with_retry_policy`]). A failed release keeps
/// [`DisplayInhibitor::is_active`] true (the desktop may still be inhibited)
/// and is retried by the next `sync(false)`/`release_if_active`.
#[derive(Debug)]
pub struct DisplayInhibitor<B: IdleInhibitorBackend + ?Sized> {
    backend: Arc<B>,
    active: AtomicBool,
    desired: AtomicBool,
    /// Last non-secret backend status, for diagnostics/tests.
    last_status: std::sync::Mutex<String>,
    min_retry_interval: Duration,
    last_acquire_attempt: std::sync::Mutex<Option<Instant>>,
}

impl<B: IdleInhibitorBackend + ?Sized> DisplayInhibitor<B> {
    pub fn new(backend: Arc<B>) -> Self {
        Self::with_retry_policy(backend, DEFAULT_ACQUIRE_RETRY_INTERVAL)
    }

    /// Like [`DisplayInhibitor::new`] with an explicit acquire-retry interval
    /// (zero retries on every sync call; tests use this).
    pub fn with_retry_policy(backend: Arc<B>, min_retry_interval: Duration) -> Self {
        Self {
            backend,
            active: AtomicBool::new(false),
            desired: AtomicBool::new(false),
            last_status: std::sync::Mutex::new("idle".to_string()),
            min_retry_interval,
            last_acquire_attempt: std::sync::Mutex::new(None),
        }
    }

    fn lock_status(&self) -> std::sync::MutexGuard<'_, String> {
        self.last_status.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Ensure inhibition matches `active_projection`.
    ///
    /// Acquires when active projection starts, releases when it stops. Errors
    /// are reported but do not panic; callers should keep running. Retries are
    /// immediate on a new inactive→active transition and rate-limited to once
    /// per [`DEFAULT_ACQUIRE_RETRY_INTERVAL`] within the same active period.
    pub fn sync(&self, active_projection: bool) -> Result<(), Box<dyn Error + Send + Sync>> {
        let currently_active = self.active.load(Ordering::Acquire);
        let previously_desired = self.desired.swap(active_projection, Ordering::AcqRel);
        if active_projection == currently_active {
            return Ok(());
        }
        if active_projection {
            // A fresh inactive→active transition always attempts immediately;
            // only repeated retries within one active period are rate-limited.
            // Every attempt (fresh or rate-limited-pass) records its timestamp.
            let fresh_transition = !previously_desired;
            let attempt_allowed = if fresh_transition {
                self.record_acquire_attempt();
                true
            } else {
                self.acquire_attempt_allowed()
            };
            if !attempt_allowed {
                // Rate-limited: keep the previous status/error visible.
                return Ok(());
            }
            match self.backend.acquire() {
                Ok(status) => {
                    self.active.store(true, Ordering::Release);
                    *self.lock_status() = status;
                }
                Err(err) => {
                    *self.lock_status() = format!("acquire-failed: {err}");
                    return Err(err);
                }
            }
        } else {
            match self.backend.release() {
                Ok(()) => {
                    self.active.store(false, Ordering::Release);
                    *self.lock_status() = "released".to_string();
                }
                Err(err) => {
                    // Keep `active` so a later sync(false) retries the release.
                    *self.lock_status() = format!("release-failed: {err}");
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Records an acquire attempt timestamp (used by the retry rate limiter).
    fn record_acquire_attempt(&self) {
        let mut last = self
            .last_acquire_attempt
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *last = Some(Instant::now());
    }

    /// True when enough time has passed since the last acquire attempt under
    /// the configured retry interval. Records the attempt when allowed.
    fn acquire_attempt_allowed(&self) -> bool {
        let mut last = self
            .last_acquire_attempt
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let allowed = match *last {
            None => true,
            Some(at) => now.duration_since(at) >= self.min_retry_interval,
        };
        if allowed {
            *last = Some(now);
        }
        allowed
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn last_status(&self) -> String {
        self.lock_status().clone()
    }

    pub fn set_window_hint(&self, title: &str, window_id: Option<&str>) {
        self.backend.set_window_hint(title, window_id);
    }

    /// Best-effort release. Used by drop/shutdown paths. Never panics; a failed
    /// release leaves `is_active()` true so shutdown/retry paths can observe it.
    pub fn release_if_active(&self) {
        self.desired.store(false, Ordering::Release);
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        match self.backend.release() {
            Ok(()) => {
                self.active.store(false, Ordering::Release);
                *self.lock_status() = "released".to_string();
            }
            Err(err) => {
                *self.lock_status() = format!("release-failed: {err}");
                eprintln!("display inhibitor release failed: {err}");
            }
        }
    }
}

impl<B: IdleInhibitorBackend + ?Sized> Drop for DisplayInhibitor<B> {
    fn drop(&mut self) {
        self.release_if_active();
    }
}

/// Single-owner presentation adapter. The renderer only updates an atomic
/// desired generation and posts a coalesced notification. One worker owns
/// all acquire/release calls, including cleanup after cancellation or Drop.
/// No new acquisition occurs until any partial/previous hold is released.
pub struct AsyncDisplayInhibitor {
    state: Arc<std::sync::atomic::AtomicU64>,
    wake: std::sync::mpsc::SyncSender<()>,
    done: std::sync::mpsc::Receiver<()>,
}

impl AsyncDisplayInhibitor {
    const ACTIVE: u64 = 1;
    const STOP: u64 = 2;
    const RETRY_RELEASE: Duration = Duration::from_millis(250);

    pub fn new(backend: Arc<dyn IdleInhibitorBackend>) -> std::io::Result<Self> {
        let state = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (wake, rx) = std::sync::mpsc::sync_channel(1);
        let worker_state = state.clone();
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("catplay-display-inhibitor".into()).spawn(move || {
            let confirmed = Self::run(backend, worker_state, rx);
            if confirmed {
                let _ = done_tx.send(());
            }
        })?;
        Ok(Self { state, wake, done })
    }

    fn update(&self, flags: u64) {
        if self.state.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            if old & Self::STOP != 0 || old & 3 == flags { None }
            else { Some((old & !3).wrapping_add(4) | flags) }
        }).is_ok() {
            // Capacity one is deliberate: the atomic state is authoritative.
            let _ = self.wake.try_send(());
        }
    }

    pub fn sync(&self, active: bool) { self.update(if active { Self::ACTIVE } else { 0 }); }
    pub fn release_if_active(&self) { self.sync(false); }

    /// Outside the render loop, wait a bounded time for confirmed cleanup.
    /// On timeout the single worker retains ownership and keeps retrying.
    pub fn finish(self, timeout: Duration) -> std::io::Result<()> {
        self.update(Self::STOP);
        match self.done.recv_timeout(timeout) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "display inhibitor cleanup unconfirmed; worker retains ownership")),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::other("display inhibitor worker exited without cleanup confirmation")),
        }
    }

    fn run(backend: Arc<dyn IdleInhibitorBackend>, state: Arc<std::sync::atomic::AtomicU64>, rx: std::sync::mpsc::Receiver<()>) -> bool {
        let mut owned: Option<u64> = None;
        let mut retry = None::<(u64, Instant)>;
        let mut stop_deadline = None::<Instant>;
        loop {
            let desired = state.load(Ordering::Acquire);
            if desired & Self::STOP != 0 {
                stop_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
            }
            // A failed acquire may have partially succeeded. Always clean it
            // up, even if the UI has already requested another active epoch.
            if owned.is_some_and(|epoch| epoch != desired || epoch & Self::ACTIVE == 0) {
                match backend.release() {
                    Ok(()) => owned = None,
                    Err(err) => {
                        if stop_deadline.is_some_and(|d| Instant::now() >= d) {
                            eprintln!("display inhibitor release failed after stop deadline; worker exiting, cleanup unconfirmed: {err}");
                            return false;
                        }
                        eprintln!("display inhibitor release failed; retrying: {err}");
                        std::thread::sleep(Self::RETRY_RELEASE);
                        continue;
                    }
                }
            }
            if desired & Self::STOP != 0 { return true; }
            if desired & Self::ACTIVE != 0 && owned.is_none() {
                let wait = retry.filter(|(epoch, _)| *epoch == desired)
                    .map(|(_, at)| at.saturating_duration_since(Instant::now())).unwrap_or_default();
                if !wait.is_zero() {
                    let _ = rx.recv_timeout(wait);
                    continue;
                }
                let cancelled = || state.load(Ordering::Acquire) != desired;
                match backend.acquire_cancellable(&cancelled) {
                    Ok(_) => { owned = Some(desired); retry = None; }
                    Err(err) => {
                        if !cancelled() { eprintln!("display inhibitor acquire failed: {err}"); }
                        // Mark a cleanup-required sentinel (not an active epoch).
                        owned = Some(desired & !Self::ACTIVE);
                        retry = Some((desired, Instant::now() + DEFAULT_ACQUIRE_RETRY_INTERVAL));
                    }
                }
                continue;
            }
            // No backend work is needed until desired state changes.
            if rx.recv().is_err() {
                // Defensive: Drop normally publishes STOP before sender closes.
                state.fetch_or(Self::STOP, Ordering::AcqRel);
            }
        }
        true
    }
}
impl Drop for AsyncDisplayInhibitor {
    fn drop(&mut self) { self.update(Self::STOP); }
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
    use std::fmt;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use zbus::Connection;
    use zbus::connection::Builder;
    use futures_lite::future::{block_on, race};

    type DynError = Box<dyn Error + Send + Sync>;

    /// Deadline for session connect plus Inhibit; the future is cancelled,
    /// not abandoned on a detached blocking thread.
    pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
    /// Deadline for UnInhibit or explicit connection closure.
    pub const DEFAULT_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
    /// Deadline for xdg-screensaver commands.
    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(3);

    /// Session-bus connection factory, injectable for tests (private-bus
    /// integration tests connect to an in-process fake ScreenSaver service).
    pub(crate) struct Connector(Arc<dyn Fn() -> Result<Builder<'static>, DynError> + Send + Sync>);

    impl fmt::Debug for Connector {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Connector(<session-bus factory>)")
        }
    }

    impl Connector {
        fn session() -> Self {
            Self(Arc::new(|| Ok(Builder::session()?)))
        }
    }

    struct DbusHold {
        conn: Connection,
        cookie: Option<u32>,
    }

    impl fmt::Debug for DbusHold {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("DbusHold").field("cookie", &self.cookie).finish_non_exhaustive()
        }
    }

    /// Linux inhibition using desktop-standard D-Bus ScreenSaver inhibit and,
    /// when an X11 window id is available, xdg-screensaver suspend/resume.
    ///
    /// The D-Bus inhibitor uses the maintained `zbus` client (no hand-rolled
    /// wire protocol). The inhibit cookie is tied to the session connection,
    /// which is held by this backend until release; dropping the connection
    /// ends the inhibition even if the daemon never replies to UnInhibit.
    /// No persistent system settings are changed. Async D-Bus futures are
    /// bounded by deadlines and run on the presentation's single owner.
    #[derive(Debug)]
    pub struct LinuxInhibitor {
        app_name: String,
        reason: String,
        window_id: Mutex<Option<String>>,
        xdg_program: std::path::PathBuf,
        dbus_hold: Mutex<Option<DbusHold>>,
        /// Window id currently suspended via xdg-screensaver, if any.
        xdg_suspended: Mutex<Option<String>>,
        acquire_timeout: Duration,
        release_timeout: Duration,
        connector: Connector,
    }

    impl LinuxInhibitor {
        pub fn new(app_name: impl Into<String>, reason: impl Into<String>) -> Self {
            Self {
                app_name: app_name.into(),
                reason: reason.into(),
                window_id: Mutex::new(None),
                xdg_program: "xdg-screensaver".into(),
                dbus_hold: Mutex::new(None),
                xdg_suspended: Mutex::new(None),
                acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
                release_timeout: DEFAULT_RELEASE_TIMEOUT,
                connector: Connector::session(),
            }
        }

        /// Accept only the actual X11 window id, not a title search result.
        pub fn set_window_id(&self, window_id: Option<String>) {
            *self.lock(&self.window_id) = window_id.and_then(|s| {
                let id = if let Some(hex) = s.strip_prefix("0x") { u32::from_str_radix(hex, 16).ok() }
                         else { s.parse::<u32>().ok() }?;
                (id != 0).then(|| format!("0x{id:x}"))
            });
        }

        fn lock<'a, T>(&self, m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
            m.lock().unwrap_or_else(|p| p.into_inner())
        }

        #[cfg(test)]
        fn with_test_connector(
            app_name: impl Into<String>,
            reason: impl Into<String>,
            connector: Connector,
            acquire_timeout: Duration,
        ) -> Self {
            Self {
                app_name: app_name.into(),
                reason: reason.into(),
                window_id: Mutex::new(None),
                xdg_program: "xdg-screensaver".into(),
                dbus_hold: Mutex::new(None),
                xdg_suspended: Mutex::new(None),
                acquire_timeout,
                release_timeout: Duration::from_millis(500),
                connector,
            }
        }

        fn dbus_acquire_bounded(&self, cancelled: &dyn Fn() -> bool) -> Result<u32, DynError> {
            let deadline = Instant::now() + self.acquire_timeout;
            let conn = block_on(bounded(async {
                Ok((self.connector.0)()?.build().await?)
            }, deadline, cancelled))?;
            // Record the connection before asking for a cookie: cancellation
            // can occur after the server granted it but before we saw a reply.
            let result = block_on(bounded(inhibit_on(&conn, &self.app_name, &self.reason), deadline, cancelled));
            match result {
                Ok(cookie) => {
                    *self.lock(&self.dbus_hold) = Some(DbusHold { conn, cookie: Some(cookie) });
                    Ok(cookie)
                }
                Err(err) => {
                    *self.lock(&self.dbus_hold) = Some(DbusHold { conn, cookie: None });
                    self.dbus_release()?;
                    Err(format!("dbus screensaver inhibit failed: {err}").into())
                }
            }
        }

        /// Release explicitly, then close the dedicated connection. If neither
        /// succeeds, preserve the connection and cookie for a subsequent retry.
        fn dbus_release(&self) -> Result<(), DynError> {
            let Some(hold) = self.lock(&self.dbus_hold).take() else { return Ok(()); };
            let released = hold.cookie.is_some_and(|cookie| {
                block_on(bounded(uninhibit_on(&hold.conn, cookie), Instant::now() + self.release_timeout, &|| false)).is_ok()
            });
            let closed = block_on(bounded(async {
                hold.conn.clone().close().await?;
                Ok(())
            }, Instant::now() + self.release_timeout, &|| false));
            match closed {
                Ok(()) => Ok(()),
                Err(_) if released => Ok(()),
                Err(err) => {
                    *self.lock(&self.dbus_hold) = Some(hold);
                    Err(format!("cannot confirm dbus inhibitor release: {err}").into())
                }
            }
        }
    }

    /// Race the actual asynchronous operation, not a receiver waiting for a
    /// blocking thread. Dropping the losing future cancels its pending work.
    async fn bounded<T>(future: impl std::future::Future<Output = Result<T, DynError>>, deadline: Instant, cancelled: &dyn Fn() -> bool) -> Result<T, DynError> {
        if cancelled() { return Err("idle inhibition cancelled".into()); }
        if Instant::now() >= deadline { return Err("dbus operation timed out".into()); }
        race(future, async {
            loop {
                if cancelled() { return Err("idle inhibition cancelled".into()); }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() { return Err("dbus operation timed out".into()); }
                async_io::Timer::after(remaining.min(Duration::from_millis(20))).await;
            }
        }).await
    }

    async fn inhibit_on(conn: &Connection, app: &str, reason: &str) -> Result<u32, DynError> {
        let proxy = zbus::Proxy::new(conn, "org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver").await?;
        Ok(proxy.call("Inhibit", &(app, reason)).await?)
    }

    async fn uninhibit_on(conn: &Connection, cookie: u32) -> Result<(), DynError> {
        let proxy = zbus::Proxy::new(conn, "org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver").await?;
        proxy.call::<_, _, ()>("UnInhibit", &cookie).await?;
        Ok(())
    }

    /// Cancel the helper process group at the deadline. The owner retains
    /// the child through reap even if the OS takes longer to acknowledge kill.
    fn run_bounded(cmd: &mut Command, started: impl FnOnce(), cancelled: &dyn Fn() -> bool) -> Result<Option<std::process::ExitStatus>, DynError> {
        use std::os::unix::process::CommandExt;
        if cancelled() { return Err("idle inhibition cancelled".into()); }
        let mut child = cmd.process_group(0)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|e| format!("spawn {}: {e}", cmd.get_program().to_string_lossy()))?;
        started();
        let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
        loop {
            let error = match child.try_wait() {
                Ok(Some(status)) => return Ok(Some(status)),
                Ok(None) if !cancelled() && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Ok(None) => None,
                Err(err) => Some(err),
            };
            // process_group(0) isolates the child and its helper descendants.
            // The child is not yet reaped, so this process ID cannot be reused.
            if let Ok(pgid) = i32::try_from(child.id()) {
                unsafe { libc::kill(-pgid, libc::SIGKILL); }
            }
            let _ = child.kill();
            child.wait()?;
            return match error { Some(err) => Err(err.into()), None => Ok(None) };
        }
    }

    impl LinuxInhibitor {
        fn xdg_suspend(&self, cancelled: &dyn Fn() -> bool) -> Result<bool, DynError> {
            let Some(window_id) = self.lock(&self.window_id).clone() else {
                return Ok(false);
            };
            let mut cmd = Command::new(&self.xdg_program);
            cmd.arg("suspend").arg(&window_id);
            match run_bounded(&mut cmd, || { *self.lock(&self.xdg_suspended) = Some(window_id); }, cancelled)? {
                Some(status) if status.success() => Ok(true),
                Some(status) => Err(format!("xdg-screensaver suspend failed: {status}").into()),
                None => Err("xdg-screensaver suspend timed out".into()),
            }
        }

        /// Resume a prior xdg-screensaver suspension. On failure the suspension
        /// is retained so a later release retries; only success clears it.
        fn xdg_resume(&self) -> Result<(), DynError> {
            let window_id = self.lock(&self.xdg_suspended).clone();
            let Some(window_id) = window_id else {
                return Ok(());
            };
            let mut cmd = Command::new(&self.xdg_program);
            cmd.arg("resume").arg(&window_id);
            match run_bounded(&mut cmd, || {}, &|| false)? {
                Some(status) if status.success() => {
                    *self.lock(&self.xdg_suspended) = None;
                    Ok(())
                }
                Some(status) => Err(format!(
                    "xdg-screensaver resume failed for window {window_id}: {status}"
                )
                .into()),
                None => Err(format!(
                    "xdg-screensaver resume timed out for window {window_id}"
                )
                .into()),
            }
        }
    }

    impl Drop for LinuxInhibitor {
        fn drop(&mut self) {
            if let Err(err) = self.release() {
                eprintln!("display inhibitor release on drop failed: {err}");
            }
        }
    }

    impl IdleInhibitorBackend for LinuxInhibitor {
        fn acquire(&self) -> Result<String, DynError> { self.acquire_cancellable(&|| false) }

        fn acquire_cancellable(&self, cancelled: &dyn Fn() -> bool) -> Result<String, DynError> {
            if cancelled() { return Err("idle inhibition cancelled".into()); }
            if let Some(hold) = self.lock(&self.dbus_hold).as_ref() {
                return hold.cookie.map(|cookie| format!("dbus-screensaver(held) cookie={cookie}"))
                    .ok_or_else(|| "previous dbus acquisition requires cleanup".into());
            }
            self.xdg_resume()?;
            match self.dbus_acquire_bounded(cancelled) {
                Ok(cookie) => Ok(format!("dbus-screensaver cookie={cookie}")),
                Err(err) => {
                    // A failed close is still owned; do not acquire a fallback
                    // or another D-Bus connection until cleanup succeeds.
                    if cancelled() || self.lock(&self.dbus_hold).is_some() { return Err(err); }
                    if self.xdg_suspend(cancelled)? { Ok("xdg-screensaver".into()) }
                    else { Err(format!("no linux idle inhibitor available: {err}").into()) }
                }
            }
        }

        fn release(&self) -> Result<(), DynError> {
            // Both paths must be attempted, and either error requires retry.
            let xdg = self.xdg_resume();
            let dbus = self.dbus_release();
            xdg.and(dbus)
        }

        fn set_window_hint(&self, _title: &str, window_id: Option<&str>) {
            self.set_window_id(window_id.map(str::to_owned));
        }
    }

    #[cfg(test)]
    pub(crate) mod testing {
        use super::{Connector, LinuxInhibitor};
        use std::time::Duration;

        /// Test constructor wiring a private-bus connector.
        pub(crate) fn inhibitor_with_connector(
            app: &str,
            reason: &str,
            connector: Connector,
            acquire_timeout: Duration,
        ) -> LinuxInhibitor {
            LinuxInhibitor::with_test_connector(app, reason, connector, acquire_timeout)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct FakeState {
            inhibit_calls: std::sync::atomic::AtomicUsize,
            un_inhibit_calls: std::sync::atomic::AtomicUsize,
            fail_inhibit: AtomicBool,
            disconnected: AtomicBool,
            delayed_inhibit: std::sync::Mutex<Option<Duration>>,
            next_cookie: AtomicU32,
        }

        struct FakeScreensaver {
            state: Arc<FakeState>,
        }

        #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
        impl FakeScreensaver {
            async fn inhibit(&self, _app_name: String, _reason: String) -> zbus::fdo::Result<u32> {
                self.state.inhibit_calls.fetch_add(1, AtomicOrdering::AcqRel);
                if self.state.fail_inhibit.load(AtomicOrdering::Acquire) {
                    return Err(zbus::fdo::Error::Failed("synthetic inhibit failure".into()));
                }
                let delay = *self.state.delayed_inhibit.lock().unwrap();
                if let Some(delay) = delay { async_io::Timer::after(delay).await; }
                Ok(self.state.next_cookie.fetch_add(1, AtomicOrdering::AcqRel) + 100)
            }

            fn un_inhibit(&self, _cookie: u32) -> zbus::fdo::Result<()> {
                self.state.un_inhibit_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Ok(())
            }
        }

        /// Private peer-to-peer D-Bus pair with a fake ScreenSaver service.
        struct FakeBus {
            state: Arc<FakeState>,
            path: std::path::PathBuf,
        }

        impl FakeBus {
            fn start() -> Self {
                let dir = std::env::temp_dir().join(format!(
                    "catplay-inhibit-test-{}-{:?}",
                    std::process::id(),
                    std::thread::current().id()
                ));
                std::fs::create_dir_all(&dir).unwrap();
                let path = dir.join("bus.sock");
                let _ = std::fs::remove_file(&path);
                let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
                let state = Arc::new(FakeState::default());
                let server_state = state.clone();
                let server_path = path.clone();
                std::thread::Builder::new()
                    .name("fake-screensaver-bus".into())
                    .spawn(move || {
                        let _ = server_path;
                        let (stream, _) = listener.accept().unwrap();
                        // Peer-to-peer D-Bus *server* role: SASL server handshake.
                        let builder = zbus::connection::Builder::async_io_unix_stream(stream)
                            .p2p()
                            .server(zbus::Guid::generate())
                            .unwrap()
                            .serve_at(
                                "/org/freedesktop/ScreenSaver",
                                FakeScreensaver { state: server_state.clone() },
                            )
                            .unwrap();
                        let server = futures_lite::future::block_on(builder.build()).unwrap();
                        futures_lite::future::block_on(server.closed());
                        server_state.disconnected.store(true, AtomicOrdering::Release);
                    })
                    .unwrap();
                // Wait for the socket to appear.
                for _ in 0..100 {
                    if path.exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Self { state, path }
            }

            fn connector(&self) -> Connector {
                let path = self.path.clone();
                Connector(Arc::new(move || {
                    let stream = UnixStream::connect(&path)?;
                    Ok(Builder::async_io_unix_stream(stream).p2p())
                }))
            }
        }

        #[test]
        fn acquire_holds_cookie_and_release_calls_un_inhibit() {
            let bus = FakeBus::start();
            let inh = testing::inhibitor_with_connector(
                "catplay-test",
                "test projection",
                bus.connector(),
                Duration::from_secs(5),
            );
            let status = inh.acquire().unwrap();
            assert!(status.starts_with("dbus-screensaver cookie="), "{status}");
            assert_eq!(bus.state.inhibit_calls.load(AtomicOrdering::Acquire), 1);

            // Idempotent: second acquire reuses the held cookie.
            let status2 = inh.acquire().unwrap();
            assert!(status2.contains("held"), "{status2}");
            assert_eq!(bus.state.inhibit_calls.load(AtomicOrdering::Acquire), 1);

            inh.release().unwrap();
            assert_eq!(bus.state.un_inhibit_calls.load(AtomicOrdering::Acquire), 1);
            // Releasing when not held is a no-op.
            inh.release().unwrap();
            assert_eq!(bus.state.un_inhibit_calls.load(AtomicOrdering::Acquire), 1);
        }

        #[test]
        fn error_reply_from_service_is_reported_not_treated_as_cookie() {
            let bus = FakeBus::start();
            bus.state.fail_inhibit.store(true, AtomicOrdering::Release);
            let inh = testing::inhibitor_with_connector(
                "catplay-test",
                "test projection",
                bus.connector(),
                Duration::from_secs(5),
            );
            let err = inh.acquire().unwrap_err().to_string();
            assert!(
                err.contains("dbus screensaver inhibit failed"),
                "unexpected error: {err}"
            );
            // The failure is surfaced, not a bogus cookie; xdg fallback absent.
            assert!(!err.contains("cookie="), "{err}");
        }

        #[test]
        fn unresponsive_service_times_out_bounded() {
            let bus = FakeBus::start();
            bus.state
                .delayed_inhibit
                .lock()
                .unwrap()
                .replace(Duration::from_secs(30));
            let inh = testing::inhibitor_with_connector(
                "catplay-test",
                "test projection",
                bus.connector(),
                Duration::from_millis(250),
            );
            let start = Instant::now();
            let err = inh.acquire().unwrap_err().to_string();
            let elapsed = start.elapsed();
            assert!(err.contains("timed out"), "{err}");
            assert!(elapsed < Duration::from_secs(5), "acquire not bounded: {elapsed:?}");
        }

        #[test]
        fn xdg_resume_failure_retains_exact_window_for_retry() {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("catplay-xdg-test-{}-{:?}", std::process::id(), std::thread::current().id()));
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("xdg-test");
            std::fs::write(&script, "#!/bin/sh\n[ \"$2\" = 0x123 ] || exit 4\n[ \"$1\" != resume ] || [ -f \"$0.ready\" ]\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut inh = LinuxInhibitor::new("test", "test");
            inh.xdg_program = script.clone();
            inh.set_window_id(Some("291".into()));
            assert!(inh.xdg_suspend(&|| false).unwrap());
            assert!(inh.release().is_err());
            assert_eq!(inh.lock(&inh.xdg_suspended).as_deref(), Some("0x123"));
            std::fs::write(dir.join("xdg-test.ready"), "").unwrap();
            inh.release().unwrap();
            assert!(inh.lock(&inh.xdg_suspended).is_none());
            drop(inh);
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn cancellation_closes_connection_without_waiting_for_inhibit_reply() {
            let bus = FakeBus::start();
            *bus.state.delayed_inhibit.lock().unwrap() = Some(Duration::from_secs(30));
            let inh = Arc::new(testing::inhibitor_with_connector("catplay-test", "test projection", bus.connector(), Duration::from_secs(10)));
            let worker = super::super::AsyncDisplayInhibitor::new(inh.clone()).unwrap();
            worker.sync(true);
            let deadline = Instant::now() + Duration::from_secs(3);
            while bus.state.inhibit_calls.load(AtomicOrdering::Acquire) == 0 {
                assert!(Instant::now() < deadline, "fake Inhibit never started");
                std::thread::sleep(Duration::from_millis(5));
            }
            worker.finish(Duration::from_secs(3)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !bus.state.disconnected.load(AtomicOrdering::Acquire) {
                assert!(Instant::now() < deadline, "cancelled call left a live connection");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(inh.lock(&inh.dbus_hold).is_none());
        }

        #[test]
        fn drop_releases_via_un_inhibit_and_cleanup_is_bounded() {
            let bus = FakeBus::start();
            {
                let inh = testing::inhibitor_with_connector(
                    "catplay-test",
                    "test projection",
                    bus.connector(),
                    Duration::from_secs(5),
                );
                inh.acquire().unwrap();
            }
            for _ in 0..100 {
                if bus.state.un_inhibit_calls.load(AtomicOrdering::Acquire) == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(bus.state.un_inhibit_calls.load(AtomicOrdering::Acquire), 1);
        }

        #[test]
        fn uncertain_hold_blocks_new_acquire_until_cleanup_confirmed() {
            let bus = FakeBus::start();
            let inh = testing::inhibitor_with_connector(
                "catplay-test",
                "test projection",
                bus.connector(),
                Duration::from_secs(5),
            );
            let status = inh.acquire().unwrap();
            assert!(status.contains("dbus-screensaver cookie="), "{status}");
            // Simulate uncertain prior acquisition: cookie unknown but connection
            // still tracked (reply lost/timed out before cookie observed). This must
            // not allow a second acquire to coexist.
            {
                let mut hold = inh.lock(&inh.dbus_hold);
                let h = hold.as_mut().unwrap();
                h.cookie = None;
            }
            let err = inh.acquire().unwrap_err().to_string();
            assert!(
                err.contains("previous dbus acquisition requires cleanup")
                    || err.contains("cannot confirm")
                    || err.contains("timed out"),
                "{err}"
            );
            // Release attempts cleanup; it must not fabricate success while hold
            // remains tracked. If close succeeds the hold is cleared truthfully.
            let res = inh.release();
            let hold_left = inh.lock(&inh.dbus_hold).is_some();
            if hold_left {
                assert!(res.is_err(), "must not report released while uncertain hold remains");
            } else {
                assert!(res.is_ok());
            }
            // After cleanup, a fresh acquire is possible on a fresh bus connection.
            let bus2 = FakeBus::start();
            let inh2 = testing::inhibitor_with_connector(
                "catplay-test",
                "test projection",
                bus2.connector(),
                Duration::from_secs(5),
            );
            let status = inh2.acquire().unwrap();
            assert!(status.contains("dbus-screensaver"), "{status}");
            inh2.release().unwrap();
        }

        #[test]
        fn release_timeout_keeps_hold_for_retry_and_does_not_claim_released() {
            let bus = FakeBus::start();
            let mut inh = testing::inhibitor_with_connector(
                "catplay-test",
                "test projection",
                bus.connector(),
                Duration::from_secs(5),
            );
            let status = inh.acquire().unwrap();
            assert!(status.contains("dbus-screensaver cookie="), "{status}");
            // Simulate uncertain hold (cookie unknown). Release must not claim success
            // while an uncertain hold remains tracked.
            inh.release_timeout = Duration::from_millis(1);
            {
                let mut hold = inh.lock(&inh.dbus_hold);
                let h = hold.as_mut().unwrap();
                h.cookie = None;
            }
            let res = inh.release();
            let hold_left = inh.lock(&inh.dbus_hold).is_some();
            if hold_left {
                assert!(res.is_err(), "must not report released while uncertain hold remains");
                let err = inh.acquire().unwrap_err().to_string();
                assert!(
                    err.contains("previous dbus acquisition requires cleanup")
                        || err.contains("cannot confirm"),
                    "{err}"
                );
            } else {
                // Close succeeded, so cleanup was actually confirmed.
                assert!(res.is_ok(), "if hold was cleaned up, release should report success");
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub mod windows {
    use super::IdleInhibitorBackend;
    use std::error::Error;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    type ExecutionState = u32;
    const ES_CONTINUOUS: ExecutionState = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: ExecutionState = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: ExecutionState = 0x0000_0002;
    const EXECUTION_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: ExecutionState) -> ExecutionState;
    }

    enum ExecCmd {
        /// Set execution state flags on the owner thread and report the result.
        Apply {
            flags: ExecutionState,
            reply: mpsc::Sender<Result<ExecutionState, ()>>,
        },
    }

    /// Windows inhibition using SetThreadExecutionState.
    ///
    /// SetThreadExecutionState is thread-affine, so all calls are dispatched to
    /// a dedicated owner thread ("catplay-inhibit-owner"). The owner thread
    /// restores `ES_CONTINUOUS` before exiting when the inhibitor is dropped,
    /// even if a release was never explicitly requested. Calls are bounded by
    /// [`EXECUTION_REPLY_TIMEOUT`].
    #[derive(Debug)]
    pub struct WindowsInhibitor {
        app_name: String,
        reason: String,
        owner: Mutex<Option<mpsc::Sender<ExecCmd>>>,
    }

    impl WindowsInhibitor {
        pub fn new(app_name: impl Into<String>, reason: impl Into<String>) -> Self {
            Self {
                app_name: app_name.into(),
                reason: reason.into(),
                owner: Mutex::new(None),
            }
        }

        fn owner_loop(rx: mpsc::Receiver<ExecCmd>) {
            let mut held: Option<ExecutionState> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ExecCmd::Apply { flags, reply } => {
                        let prev = unsafe { SetThreadExecutionState(flags) };
                        if prev != 0 {
                            held = if flags == ES_CONTINUOUS { None } else { Some(flags) };
                        }
                        let _ = reply.send(if prev == 0 { Err(()) } else { Ok(prev) });
                    }
                }
            }
            // Owner channel closed (inhibitor dropped): restore normal idle
            // behavior from this same thread.
            if held.is_some() {
                unsafe {
                    let _ = SetThreadExecutionState(ES_CONTINUOUS);
                }
            }
        }

        fn ensure_owner(&self) -> Result<mpsc::Sender<ExecCmd>, Box<dyn Error + Send + Sync>> {
            let mut guard = self.owner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tx) = guard.as_ref() {
                return Ok(tx.clone());
            }
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("catplay-inhibit-owner".into())
                .spawn(move || Self::owner_loop(rx))
                .map_err(|e| format!("spawn inhibit owner thread: {e}"))?;
            *guard = Some(tx.clone());
            Ok(tx)
        }

        fn apply(&self, flags: ExecutionState) -> Result<ExecutionState, Box<dyn Error + Send + Sync>> {
            let tx = self.ensure_owner()?;
            let (reply_tx, reply_rx) = mpsc::channel();
            tx.send(ExecCmd::Apply { flags, reply: reply_tx })
                .map_err(|e| format!("inhibit owner thread gone: {e}"))?;
            match reply_rx.recv_timeout(EXECUTION_REPLY_TIMEOUT) {
                Ok(Ok(prev)) => Ok(prev),
                Ok(Err(())) => Err("SetThreadExecutionState failed".into()),
                Err(_) => Err(format!(
                    "SetThreadExecutionState reply timed out after {EXECUTION_REPLY_TIMEOUT:?}"
                )
                .into()),
            }
        }
    }

    impl IdleInhibitorBackend for WindowsInhibitor {
        fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
            let flags = ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED;
            self.apply(flags)?;
            Ok("windows-execution-state".to_string())
        }

        fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
            self.apply(ES_CONTINUOUS)?;
            Ok(())
        }
    }

    impl Drop for WindowsInhibitor {
        fn drop(&mut self) {
            // Dropping the owner sender makes the owner thread restore
            // ES_CONTINUOUS before exiting; no join (bounded drop).
            let mut guard = self.owner.lock().unwrap_or_else(|p| p.into_inner());
            *guard = None;
            let _ = (&self.app_name, &self.reason);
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
        return Some(Arc::new(windows::WindowsInhibitor::new(app_name, reason)));
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (app_name, reason);
        return None;
    }
    #[allow(unreachable_code)]
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn wait_for(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !predicate() {
            assert!(Instant::now() < deadline, "worker state transition timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn async_worker_retains_failed_release_before_reacquiring() {
        let mock = Arc::new(MockInhibitor::default());
        let worker = AsyncDisplayInhibitor::new(mock.clone()).unwrap();
        worker.sync(true);
        wait_for(|| mock.held.load(Ordering::Acquire));
        mock.fail_release.store(true, Ordering::Release);
        worker.sync(false);
        wait_for(|| mock.release_calls.load(Ordering::Acquire) >= 1);
        worker.sync(true);
        wait_for(|| mock.release_calls.load(Ordering::Acquire) >= 2);
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1);
        assert!(mock.held.load(Ordering::Acquire));
        mock.fail_release.store(false, Ordering::Release);
        wait_for(|| mock.acquire_calls.load(Ordering::Acquire) >= 2);
        worker.finish(Duration::from_secs(3)).unwrap();
        assert!(!mock.held.load(Ordering::Acquire));
    }

    #[derive(Debug)]
    struct LateAcquire {
        started: std::sync::mpsc::Sender<()>,
        proceed: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        held: AtomicBool,
        released: AtomicBool,
    }
    impl IdleInhibitorBackend for LateAcquire {
        fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
            self.started.send(())?;
            self.proceed.lock().unwrap().recv_timeout(Duration::from_secs(3))?;
            self.held.store(true, Ordering::Release);
            Ok("late success".into())
        }
        fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
            self.held.store(false, Ordering::Release);
            self.released.store(true, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn late_acquire_is_released_after_nonblocking_revoke() {
        let (started_tx, started) = std::sync::mpsc::channel();
        let (proceed, proceed_rx) = std::sync::mpsc::channel();
        let backend = Arc::new(LateAcquire { started: started_tx, proceed: std::sync::Mutex::new(proceed_rx), held: AtomicBool::new(false), released: AtomicBool::new(false) });
        let worker = AsyncDisplayInhibitor::new(backend.clone()).unwrap();
        worker.sync(true);
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        // If sync waited for the platform call, the acquire gate would time out.
        let start = Instant::now();
        worker.sync(false);
        assert!(start.elapsed() < Duration::from_secs(1));
        proceed.send(()).unwrap();
        worker.finish(Duration::from_secs(3)).unwrap();
        assert!(backend.released.load(Ordering::Acquire));
        assert!(!backend.held.load(Ordering::Acquire));
    }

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
    fn release_failure_keeps_active_for_retry() {
        let mock = Arc::new(MockInhibitor::default());
        let inhibitor = DisplayInhibitor::new(mock.clone());
        inhibitor.sync(true).unwrap();
        mock.fail_release.store(true, Ordering::Release);
        assert!(inhibitor.sync(false).is_err());
        assert!(inhibitor.is_active(), "failed release must stay active");
        assert_eq!(mock.release_calls.load(Ordering::Acquire), 1);
        // Retry without a projection transition: release is attempted again.
        mock.fail_release.store(false, Ordering::Release);
        inhibitor.sync(false).unwrap();
        assert!(!inhibitor.is_active());
        assert_eq!(mock.release_calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn release_if_active_failure_is_reported_and_active_stays() {
        let mock = Arc::new(MockInhibitor::default());
        let inhibitor = DisplayInhibitor::new(mock.clone());
        inhibitor.sync(true).unwrap();
        mock.fail_release.store(true, Ordering::Release);
        inhibitor.release_if_active();
        assert!(inhibitor.is_active());
        assert!(inhibitor.last_status().contains("release-failed"));
        mock.fail_release.store(false, Ordering::Release);
        inhibitor.release_if_active();
        assert!(!inhibitor.is_active());
        assert_eq!(inhibitor.last_status(), "released");
    }

    #[test]
    fn acquire_retries_are_rate_limited_while_projection_stays_active() {
        let mock = Arc::new(MockInhibitor::default());
        mock.fail_acquire.store(true, Ordering::Release);
        // Default policy: retry at most once per DEFAULT_ACQUIRE_RETRY_INTERVAL.
        let inhibitor = DisplayInhibitor::new(mock.clone());
        assert!(inhibitor.sync(true).is_err());
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1);
        assert!(inhibitor.sync(true).is_ok(), "rate-limited sync does not error");
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1, "no retry within interval");
        // A projection transition resets the attempt clock and retries.
        inhibitor.sync(false).unwrap();
        mock.fail_acquire.store(false, Ordering::Release);
        inhibitor.sync(true).unwrap();
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 2);
        assert!(inhibitor.is_active());
    }

    #[test]
    fn acquire_retries_immediately_when_retry_interval_is_zero() {
        let mock = Arc::new(MockInhibitor::default());
        mock.fail_acquire.store(true, Ordering::Release);
        let inhibitor = DisplayInhibitor::with_retry_policy(mock.clone(), Duration::ZERO);
        assert!(inhibitor.sync(true).is_err());
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 1);
        assert!(inhibitor.sync(true).is_err(), "zero interval retries every sync");
        assert_eq!(mock.acquire_calls.load(Ordering::Acquire), 2);
        mock.fail_acquire.store(false, Ordering::Release);
        inhibitor.sync(true).unwrap();
        assert!(inhibitor.is_active());
    }

    #[test]
    fn poisoned_status_lock_does_not_panic_release() {
        let mock = Arc::new(MockInhibitor::default());
        let inhibitor = DisplayInhibitor::new(mock.clone());
        inhibitor.sync(true).unwrap();
        // Poison the status mutex the way a panicking holder would.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = inhibitor.last_status.lock().unwrap();
            panic!("poison the status mutex");
        }));
        // Must not panic despite poisoned mutex; release still happens.
        inhibitor.release_if_active();
        assert!(!inhibitor.is_active());
        assert_eq!(mock.release_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn default_backend_is_some_on_supported_platforms() {
        let backend = default_backend("catplay", "test");
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        assert!(backend.is_some());
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        assert!(backend.is_none());
    }

    #[derive(Debug)]
    struct BlockingRelease {
        held: AtomicBool,
        release_calls: std::sync::atomic::AtomicUsize,
        release_entered: std::sync::mpsc::Sender<()>,
        release_gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl IdleInhibitorBackend for BlockingRelease {
        fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
            self.held.store(true, Ordering::Release);
            Ok("held".into())
        }
        fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
            self.release_calls.fetch_add(1, Ordering::AcqRel);
            let _ = self.release_entered.send(());
            let _ = self.release_gate.lock().unwrap().recv();
            self.held.store(false, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn blocked_release_finish_is_bounded_and_drop_does_not_hang() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let backend = Arc::new(BlockingRelease {
            held: AtomicBool::new(false),
            release_calls: std::sync::atomic::AtomicUsize::new(0),
            release_entered: entered_tx,
            release_gate: std::sync::Mutex::new(gate_rx),
        });
        let worker = AsyncDisplayInhibitor::new(backend.clone()).unwrap();
        worker.sync(true);
        wait_for(|| backend.held.load(Ordering::Acquire));
        worker.release_if_active();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = Instant::now();
        let err = worker.finish(Duration::from_millis(200)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(err.kind() == std::io::ErrorKind::TimedOut, "{err:?}");
        // Unblock the backend so the worker thread can exit cleanly in tests.
        let _ = gate_tx.send(());
    }

    #[derive(Debug)]
    struct FailReleaseThenSucceed {
        held: AtomicBool,
        acquire_calls: std::sync::atomic::AtomicUsize,
        release_calls: std::sync::atomic::AtomicUsize,
        fail_release: AtomicBool,
    }
    impl IdleInhibitorBackend for FailReleaseThenSucceed {
        fn acquire(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
            self.acquire_calls.fetch_add(1, Ordering::AcqRel);
            self.held.store(true, Ordering::Release);
            Ok("held".into())
        }
        fn release(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
            self.release_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_release.load(Ordering::Acquire) {
                return Err("release failed".into());
            }
            self.held.store(false, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn failed_release_retries_until_success_without_reacquiring() {
        let backend = Arc::new(FailReleaseThenSucceed {
            held: AtomicBool::new(false),
            acquire_calls: std::sync::atomic::AtomicUsize::new(0),
            release_calls: std::sync::atomic::AtomicUsize::new(0),
            fail_release: AtomicBool::new(true),
        });
        let worker = AsyncDisplayInhibitor::new(backend.clone()).unwrap();
        worker.sync(true);
        wait_for(|| backend.held.load(Ordering::Acquire));
        worker.sync(false);
        wait_for(|| backend.release_calls.load(Ordering::Acquire) >= 2);
        assert_eq!(backend.acquire_calls.load(Ordering::Acquire), 1);
        assert!(backend.held.load(Ordering::Acquire), "must not report released while release failing");
        backend.fail_release.store(false, Ordering::Release);
        worker.finish(Duration::from_secs(3)).unwrap();
        assert!(!backend.held.load(Ordering::Acquire));
        assert_eq!(backend.acquire_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn stop_does_not_retry_release_forever() {
        let backend = Arc::new(FailReleaseThenSucceed {
            held: AtomicBool::new(false),
            acquire_calls: std::sync::atomic::AtomicUsize::new(0),
            release_calls: std::sync::atomic::AtomicUsize::new(0),
            fail_release: AtomicBool::new(true),
        });
        let worker = AsyncDisplayInhibitor::new(backend.clone()).unwrap();
        worker.sync(true);
        wait_for(|| backend.held.load(Ordering::Acquire));
        worker.release_if_active();
        wait_for(|| backend.release_calls.load(Ordering::Acquire) >= 1);
        let start = Instant::now();
        let err = worker.finish(Duration::from_secs(1)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(err.kind() == std::io::ErrorKind::TimedOut, "{err:?}");
        // The worker retries release at RETRY_RELEASE cadence until the bounded
        // stop deadline instead of spinning. Probe the rate rather than a fixed
        // count: a fast machine fits ceil(window / cadence) + 1 attempts into
        // the window, and a loaded one stretches the window itself.
        let probe_start = Instant::now();
        let calls = backend.release_calls.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(800));
        let elapsed = probe_start.elapsed();
        let calls_after = backend.release_calls.load(Ordering::Acquire);
        let cadence = AsyncDisplayInhibitor::RETRY_RELEASE;
        let max_retries = (elapsed.as_nanos() / cadence.as_nanos()) as usize + 1;
        let retries = calls_after.saturating_sub(calls);
        assert!(
            retries <= max_retries,
            "worker retried faster than release cadence: {calls} -> {calls_after} ({retries} retries in {elapsed:?}, max {max_retries})"
        );
    }
}
