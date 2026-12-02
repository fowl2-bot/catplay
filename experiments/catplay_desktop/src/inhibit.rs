//! Display idle/screen blanking inhibition for active projection.
//!
//! The inhibitor is app-owned: it is held only while projection is active and
//! released on disconnect, window close, errors, and shutdown. Backends must
//! restore normal idle/lock policy on release and must not make persistent
//! system changes. Platform calls are isolated behind [`IdleInhibitorBackend`]
//! so tests can inject a mock without touching the desktop session.
//!
//! Boundedness policy (reviews #181/#198/#201/#205):
//! - every backend acquire/release completes within a bounded timeout (the
//!   Linux D-Bus path runs on a helper thread and is abandoned, with the
//!   connection dropped, when the deadline passes);
//! - external helper processes (xdg-screensaver, xdotool) are killed and
//!   reaped after a bounded deadline;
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
}

impl AsyncDisplayInhibitor {
    const ACTIVE: u64 = 1;
    const STOP: u64 = 2;
    const RETRY_RELEASE: Duration = Duration::from_millis(250);

    pub fn new(backend: Arc<dyn IdleInhibitorBackend>) -> std::io::Result<Self> {
        let state = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (wake, rx) = std::sync::mpsc::sync_channel(1);
        let worker_state = state.clone();
        std::thread::Builder::new().name("catplay-display-inhibitor".into()).spawn(move || {
            Self::run(backend, worker_state, rx);
        })?;
        Ok(Self { state, wake })
    }

    fn update(&self, flags: u64) {
        let _ = self.state.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            if old & Self::STOP != 0 || old & 3 == flags { None }
            else { Some((old & !3).wrapping_add(4) | flags) }
        });
        // Capacity one is deliberate: the atomic state is authoritative.
        let _ = self.wake.try_send(());
    }

    pub fn sync(&self, active: bool) { self.update(if active { Self::ACTIVE } else { 0 }); }
    pub fn release_if_active(&self) { self.sync(false); }

    fn run(backend: Arc<dyn IdleInhibitorBackend>, state: Arc<std::sync::atomic::AtomicU64>, rx: std::sync::mpsc::Receiver<()>) {
        let mut owned: Option<u64> = None;
        let mut retry = None::<(u64, Instant)>;
        loop {
            let desired = state.load(Ordering::Acquire);
            // A failed acquire may have partially succeeded. Always clean it
            // up, even if the UI has already requested another active epoch.
            if owned.is_some_and(|epoch| epoch != desired || epoch & Self::ACTIVE == 0) {
                match backend.release() {
                    Ok(()) => owned = None,
                    Err(err) => {
                        eprintln!("display inhibitor release failed; retrying: {err}");
                        std::thread::sleep(Self::RETRY_RELEASE);
                        continue;
                    }
                }
            }
            if desired & Self::STOP != 0 { break; }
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
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use zbus::blocking::Connection;

    type DynError = Box<dyn Error + Send + Sync>;

    /// How long acquiring (session connect + Inhibit call) may take before the
    /// attempt is abandoned. The helper thread drops the connection when it
    /// eventually finishes, which releases any cookie it obtained.
    pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
    /// How long the UnInhibit call may take. The connection is dropped after
    /// this regardless, which ends inhibition for spec-compliant daemons.
    pub const DEFAULT_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
    /// Bounded deadline for external helper processes (xdg-screensaver, xdotool).
    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(3);

    /// Session-bus connection factory, injectable for tests (private-bus
    /// integration tests connect to an in-process fake ScreenSaver service).
    pub(crate) struct Connector(Arc<dyn Fn() -> Result<Connection, DynError> + Send + Sync>);

    impl fmt::Debug for Connector {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Connector(<session-bus factory>)")
        }
    }

    impl Connector {
        fn session() -> Self {
            Self(Arc::new(|| Ok(Connection::session()?)))
        }
    }

    struct DbusHold {
        conn: Connection,
        cookie: u32,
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
    /// No persistent system settings are changed. All D-Bus work runs on a
    /// helper thread bounded by [`DEFAULT_ACQUIRE_TIMEOUT`]/[`DEFAULT_RELEASE_TIMEOUT`].
    #[derive(Debug)]
    pub struct LinuxInhibitor {
        app_name: String,
        reason: String,
        window_title: Mutex<Option<String>>,
        window_id: Mutex<Option<String>>,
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
                window_title: Mutex::new(None),
                window_id: Mutex::new(None),
                dbus_hold: Mutex::new(None),
                xdg_suspended: Mutex::new(None),
                acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
                release_timeout: DEFAULT_RELEASE_TIMEOUT,
                connector: Connector::session(),
            }
        }

        /// Set an X11 window id (decimal or 0x...) for xdg-screensaver suspend.
        pub fn set_window_id(&self, window_id: Option<String>) {
            *self.lock(&self.window_id) = window_id.filter(|s| !s.is_empty());
        }

        /// Best-effort hint for locating an X11 window when no explicit id is set.
        pub fn set_window_title(&self, title: Option<String>) {
            *self.lock(&self.window_title) = title.filter(|s| !s.is_empty());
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
                window_title: Mutex::new(None),
                window_id: Mutex::new(None),
                dbus_hold: Mutex::new(None),
                xdg_suspended: Mutex::new(None),
                acquire_timeout,
                release_timeout: Duration::from_millis(500),
                connector,
            }
        }

        /// Run the Inhibit call on a helper thread, bounded by
        /// `acquire_timeout`. On timeout the receiver is dropped; when the
        /// helper eventually completes, its result (including the connection)
        /// is dropped too, releasing any cookie it obtained.
        fn dbus_acquire_bounded(&self) -> Result<DbusHold, DynError> {
            let (tx, rx) = mpsc::channel();
            let connector = self.connector.0.clone();
            let app = self.app_name.clone();
            let reason = self.reason.clone();
            std::thread::Builder::new()
                .name("catplay-dbus-inhibit".into())
                .spawn(move || {
                    let result = (|| -> Result<(Connection, u32), DynError> {
                        let conn = connector()?;
                        let cookie = inhibit_on(&conn, &app, &reason)?;
                        Ok((conn, cookie))
                    })();
                    // If the caller timed out, `tx.send` fails and the tuple
                    // (connection included) is dropped here: cookie released.
                    let _ = tx.send(result);
                })
                .map_err(|e| format!("spawn dbus inhibit helper: {e}"))?;
            match rx.recv_timeout(self.acquire_timeout) {
                Ok(Ok((conn, cookie))) => Ok(DbusHold { conn, cookie }),
                Ok(Err(err)) => Err(format!("dbus screensaver inhibit failed: {err}").into()),
                Err(_) => Err(format!(
                    "dbus screensaver inhibit timed out after {:?}",
                    self.acquire_timeout
                )
                .into()),
            }
        }

        /// Release the held D-Bus inhibition. Always ends the inhibition: the
        /// UnInhibit call is attempted within `release_timeout`, and the
        /// session connection is dropped afterwards regardless of the reply.
        fn dbus_release(&self) {
            let hold = self.lock(&self.dbus_hold).take();
            let Some(hold) = hold else {
                return;
            };
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("catplay-dbus-uninhibit".into())
                .spawn(move || {
                    let result = uninhibit_on(&hold.conn, hold.cookie);
                    let _ = tx.send(result);
                    // `hold.conn` is dropped here: inhibition ends on disconnect.
                })
                .map_err(|e| format!("spawn dbus release helper: {e}"))
                .err()
                .map(|err| eprintln!("display inhibitor release helper failed: {err}"));
            match rx.recv_timeout(self.release_timeout) {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!(
                    "display inhibitor dbus UnInhibit failed (connection dropped, inhibition ends): {err}"
                ),
                Err(_) => eprintln!(
                    "display inhibitor dbus UnInhibit timed out after {:?} (connection dropped, inhibition ends)",
                    self.release_timeout
                ),
            }
        }
    }

    /// Call org.freedesktop.ScreenSaver.Inhibit over `conn` and return the cookie.
    fn inhibit_on(conn: &Connection, app: &str, reason: &str) -> Result<u32, DynError> {
        let proxy = zbus::blocking::Proxy::new(
            conn,
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        )?;
        let body = (app, reason);
        let cookie: u32 = proxy.call("Inhibit", &body)?;
        Ok(cookie)
    }

    /// Call org.freedesktop.ScreenSaver.UnInhibit over `conn`.
    fn uninhibit_on(conn: &Connection, cookie: u32) -> Result<(), DynError> {
        let proxy = zbus::blocking::Proxy::new(
            conn,
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        )?;
        proxy.call::<_, _, ()>("UnInhibit", &cookie)?;
        Ok(())
    }

    /// Run a helper command with a bounded deadline; kill and reap on timeout.
    /// Returns `Ok(None)` when the command timed out, `Ok(Some(status))` when
    /// it exited. The child is always reaped (no zombies).
    fn run_bounded(cmd: &mut Command) -> Result<Option<std::process::ExitStatus>, DynError> {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", cmd.get_program().to_string_lossy()))?;
        let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
        loop {
            match child.try_wait()? {
                Some(status) => return Ok(Some(status)),
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(None);
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    impl LinuxInhibitor {
        fn resolve_window_id(&self) -> Option<String> {
            if let Some(id) = self.lock(&self.window_id).clone() {
                return Some(id);
            }
            let title = self.lock(&self.window_title).clone()?;
            // Best-effort X11 lookup; no persistent changes. Failures are ignored.
            self.resolve_window_id_captured(&title)
        }

        fn resolve_window_id_captured(&self, title: &str) -> Option<String> {
            let mut cmd = Command::new("xdotool");
            cmd.arg("search")
                .arg("--name")
                .arg("--onlyvisible")
                .arg(title);
            let mut child = cmd
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
            let text = loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        if !status.success() {
                            return None;
                        }
                        break String::from_utf8_lossy(
                            &child.stdout.take().map(|mut s| {
                                use std::io::Read;
                                let mut buf = Vec::new();
                                let _ = s.read_to_end(&mut buf);
                                buf
                            })
                            .unwrap_or_default(),
                        )
                        .into_owned();
                    }
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => return None,
                }
            };
            let id = text.lines().next()?.trim();
            if id.is_empty() { None } else { Some(id.to_string()) }
        }

        fn xdg_suspend(&self) -> Result<bool, DynError> {
            let Some(window_id) = self.resolve_window_id() else {
                return Ok(false);
            };
            let mut cmd = Command::new("xdg-screensaver");
            cmd.arg("suspend").arg(&window_id);
            match run_bounded(&mut cmd)? {
                Some(status) if status.success() => {
                    *self.lock(&self.xdg_suspended) = Some(window_id);
                    Ok(true)
                }
                Some(_) => Ok(false),
                None => {
                    eprintln!("display inhibitor xdg-screensaver suspend timed out");
                    Ok(false)
                }
            }
        }

        /// Resume a prior xdg-screensaver suspension. On failure the suspension
        /// is retained so a later release retries; only success clears it.
        fn xdg_resume(&self) -> Result<(), DynError> {
            let window_id = self.lock(&self.xdg_suspended).clone();
            let Some(window_id) = window_id else {
                return Ok(());
            };
            let mut cmd = Command::new("xdg-screensaver");
            cmd.arg("resume").arg(&window_id);
            match run_bounded(&mut cmd)? {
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
            if let Err(err) = self.xdg_resume() {
                eprintln!("display inhibitor xdg resume on drop failed: {err}");
            }
            self.dbus_release();
        }
    }

    impl IdleInhibitorBackend for LinuxInhibitor {
        fn acquire(&self) -> Result<String, DynError> {
            // Idempotent at backend level: an existing hold is reused.
            if let Some(hold) = self.lock(&self.dbus_hold).as_ref() {
                return Ok(format!("dbus-screensaver(held) cookie={}", hold.cookie));
            }
            if let Err(err) = self.xdg_resume() {
                eprintln!("display inhibitor stale xdg resume failed: {err}");
            }
            let mut status = Vec::new();
            let mut dbus_err: Option<DynError> = None;
            match self.dbus_acquire_bounded() {
                Ok(hold) => {
                    let cookie = hold.cookie;
                    *self.lock(&self.dbus_hold) = Some(hold);
                    status.push(format!("dbus-screensaver cookie={cookie}"));
                }
                Err(err) => {
                    // Do not fail hard if D-Bus is unavailable; try xdg-screensaver.
                    status.push("dbus-unavailable".to_string());
                    eprintln!("display inhibitor dbus acquire failed: {err}");
                    dbus_err = Some(err);
                }
            }
            match self.xdg_suspend() {
                Ok(true) => status.push("xdg-screensaver".to_string()),
                Ok(false) => {}
                Err(err) => eprintln!("display inhibitor xdg suspend failed: {err}"),
            }
            let dbus_ok = status.first().is_some_and(|s| s.starts_with("dbus-screensaver"));
            if !dbus_ok && status.as_slice() == ["dbus-unavailable"] {
                // Neither mechanism worked; report the primary (D-Bus) cause so
                // callers and reviews can see the exact failure.
                return Err(match dbus_err {
                    Some(err) => format!("no linux idle inhibitor available: {err}").into(),
                    None => "no linux idle inhibitor available".into(),
                });
            }
            Ok(status.join("+"))
        }

        fn release(&self) -> Result<(), DynError> {
            if let Err(err) = self.xdg_resume() {
                eprintln!("display inhibitor xdg resume failed: {err}");
            }
            self.dbus_release();
            Ok(())
        }

        fn set_window_hint(&self, title: &str, window_id: Option<&str>) {
            self.set_window_title(Some(title.to_string()));
            if let Some(id) = window_id {
                self.set_window_id(Some(id.to_string()));
            }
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
            delayed_inhibit: std::sync::Mutex<Option<Duration>>,
            next_cookie: AtomicU32,
        }

        struct FakeScreensaver {
            state: Arc<FakeState>,
        }

        #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
        impl FakeScreensaver {
            fn inhibit(&self, _app_name: String, _reason: String) -> zbus::fdo::Result<u32> {
                self.state.inhibit_calls.fetch_add(1, AtomicOrdering::AcqRel);
                if self.state.fail_inhibit.load(AtomicOrdering::Acquire) {
                    return Err(zbus::fdo::Error::Failed("synthetic inhibit failure".into()));
                }
                if let Some(delay) = *self.state.delayed_inhibit.lock().unwrap() {
                    std::thread::sleep(delay);
                }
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
                                FakeScreensaver { state: server_state },
                            )
                            .unwrap();
                        let _server = futures_lite::future::block_on(builder.build()).unwrap();
                        // Internal executor keeps serving; park this thread.
                        loop {
                            std::thread::sleep(Duration::from_secs(3600));
                        }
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
                    let conn = zbus::blocking::connection::Builder::async_io_unix_stream(stream)
                        .p2p()
                        .build()?;
                    Ok(conn)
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
}
