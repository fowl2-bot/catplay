//! Safe desktop-user audio session integration.
//!
//! When the receiver runs elevated for radio access, CPAL/ALSA/PipeWire device
//! discovery in the elevated process can fail to reach the desktop user's
//! session. This module provides an optional process-separated output path:
//! the parent process converts/reads PCM and writes bounded i16 frames to a
//! helper child that drops to the desktop user and plays through CPAL in that
//! session. No session secrets are forwarded; only minimal runtime env needed
//! for normal audio session discovery is set.
#![allow(clippy::cast_possible_truncation)]

use crate::{
    PcmFormat, PresentationSource,
    audio::{AudioConverter, AudioSpec},
};
use std::{
    io::Write,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

pub const BACKEND_ENV: &str = "CATPLAY_AUDIO_BACKEND";
pub const DESKTOP_UID_ENV: &str = "CATPLAY_DESKTOP_UID";
pub const DESKTOP_USER_ENV: &str = "CATPLAY_DESKTOP_USER";
pub const XDG_RUNTIME_DIR_ENV: &str = "CATPLAY_XDG_RUNTIME_DIR";
pub const HELPER_MODE_ENV: &str = "CATPLAY_AUDIO_HELPER";
pub const HELPER_RATE_ENV: &str = "CATPLAY_AUDIO_HELPER_RATE";
pub const HELPER_CHANNELS_ENV: &str = "CATPLAY_AUDIO_HELPER_CHANNELS";
pub const HELPER_API_ENV: &str = "CATPLAY_AUDIO_HELPER_API";
/// Optional trusted distinct helper executable (absolute path). Defaults to
/// re-exec `current_exe`. Must be a real non-symlink file, not group/world
/// writable, owned by uid 0 or the current euid. Dispatches `--audio-helper-session`.
pub const HELPER_EXE_ENV: &str = "CATPLAY_AUDIO_HELPER_EXE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    Auto,
    Cpal,
    Pulse,
    Session,
}

impl AudioBackend {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "cpal" | "in-process" | "inprocess" => Some(Self::Cpal),
            "pulse" | "pulseaudio" | "pipewire-pulse" | "libpulse-simple" => Some(Self::Pulse),
            "session" | "session-helper" | "desktop-session" => Some(Self::Session),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpal => "cpal",
            Self::Pulse => "pulse",
            Self::Session => "session",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTarget {
    pub uid: u32,
    pub gid: u32,
    pub runtime_dir: PathBuf,
    pub username: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSessionDecision {
    pub requested: AudioBackend,
    pub effective: AudioBackend,
    pub target: Option<SessionTarget>,
    pub reason: String,
}

/// Only one session helper may be live or retiring. A stuck child/pump keeps
/// this slot rather than allowing unbounded replacement helpers or threads.
static HELPER_SLOT: AtomicBool = AtomicBool::new(false);
struct HelperSlot;
impl HelperSlot {
    fn acquire() -> Result<Self, String> {
        HELPER_SLOT.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self).map_err(|_| "previous audio helper still active or retiring".into())
    }
}
impl Drop for HelperSlot {
    fn drop(&mut self) { HELPER_SLOT.store(false, Ordering::Release); }
}

type Teardown = (Option<Child>, Option<JoinHandle<()>>);
/// Start the reaper BEFORE spawning the helper, so thread allocation failure
/// cannot lose ownership of an already running child.
fn prepare_reaper(slot: Option<HelperSlot>) -> Result<std::sync::mpsc::Sender<Teardown>, String> {
    let (tx, rx) = std::sync::mpsc::channel::<Teardown>();
    std::thread::Builder::new().name("catplay-audio-reaper".into()).spawn(move || {
        let _slot = slot;
        if let Ok((child, pump)) = rx.recv() { reap_session_output(child, pump); }
    }).map_err(|e| format!("start audio reaper: {e}"))?;
    Ok(tx)
}

#[derive(Debug)]
pub struct SessionOutput {
    /// `None` only after teardown has been handed to the background reaper.
    child: Option<Child>,
    reaper: Option<std::sync::mpsc::Sender<Teardown>>,
    pump: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
    src_spec: AudioSpec,
    dst: AudioSpec,
    session_epoch: u64,
    /// Dormant until `activate`. No source reads + no pump until activation.
    dormant: bool,
}

impl SessionOutput {
    /// Explicit activation AFTER controller matching acceptance (review251).
    /// No source reads / no pump occurred while dormant. Uses the ORIGINAL
    /// controller-tagged `session_epoch` (not resampled); rechecks matching +
    /// validity + unchanged epoch before spawning pump; revoke/reacquire
    /// between ready and activation kills/flushes. No reads on failure.
    #[cfg(target_os = "linux")]
    pub fn activate(&mut self, source: &Arc<dyn PresentationSource>, fmt: PcmFormat, session_epoch: u64) -> Result<(), String> {
        if !self.dormant && self.pump.is_some() {
            return Ok(()); // already active
        }
        if self.failed.load(Ordering::Acquire) {
            self.terminate_flush();
            return Err("audio helper failed".into());
        }
        // recheck matching + immutable original session epoch before any read/pump
        if self.session_epoch != session_epoch
            || source.audio_format() != Some(fmt)
            || !source.speaker_output_owned()
            || !source.audio_valid(fmt.id)
            || source.audio_epoch(fmt.id) != session_epoch
        {
            self.terminate_flush();
            return Err("audio ownership changed between ready and activation; kill/flush".to_string());
        }
        let Some(stdin) = self.child.as_mut().and_then(|child| child.stdin.take()) else {
            self.terminate_flush();
            return Err("audio helper stdin unavailable".into());
        };
        let failed = self.failed.clone();
        let src_spec = self.src_spec;
        let dst = self.dst;
        let pump_source = source.clone();
        let pump = match std::thread::Builder::new()
            .name("catplay-audio-session-pump".to_string())
            .spawn(move || {
                if let Err(e) = pump_loop(pump_source, fmt, src_spec, dst, stdin, failed.clone(), session_epoch) {
                    eprintln!("audio session helper pump stopped: {e}");
                    failed.store(true, Ordering::Release);
                }
            }) {
            Ok(p) => p,
            Err(e) => {
                self.terminate_flush();
                return Err(format!("spawn audio pump thread: {e}"));
            }
        };
        self.pump = Some(pump);
        self.dormant = false;
        Ok(())
    }
    /// Kill the helper and hand kill/reap/join to the background reaper.
    /// Never blocks the caller (the UI thread drops outputs on stop and revoke).
    #[cfg(target_os = "linux")]
    fn terminate_flush(&mut self) {
        self.failed.store(true, Ordering::Release);
        self.hand_off_teardown();
    }
    pub fn failed(&self) -> Arc<AtomicBool> {
        self.failed.clone()
    }
    /// Stop/flush: mark failed, kill the helper child, and discard any buffered
    /// audio still queued in it. Reap and pump join run on the background
    /// reaper and never block the caller.
    pub fn stop_and_flush(mut self) {
        self.failed.store(true, Ordering::Release);
        self.hand_off_teardown();
    }

    /// Kill the child, then move the child and pump into a reaper thread that
    /// waits for the child and joins the pump. The only blocking call on the
    /// caller's thread is the non-blocking `kill` syscall. Killing closes the
    /// helper's stdin, so a pump blocked in `write_all` gets EPIPE and exits.
    fn hand_off_teardown(&mut self) {
        let mut child = self.child.take();
        let pump = self.pump.take();
        if child.is_none() && pump.is_none() {
            return;
        }
        if let Some(child) = child.as_mut() {
            let _ = child.kill();
        }
        if let Some(reaper) = self.reaper.take() {
            if reaper.send((child, pump)).is_err() {
                // The worker only exits after receiving this single job.
                // This is an invariant violation, not a normal retry path.
                let _ = writeln!(std::io::stderr(), "audio reaper unexpectedly exited");
            }
        }
    }
}

impl Drop for SessionOutput {
    fn drop(&mut self) {
        self.failed.store(true, Ordering::Release);
        self.hand_off_teardown();
    }
}

/// Explicit cleanup deadline for a retired helper (kill/reap + pump join).
/// Teardown never blocks the caller; a child/pump still wedged at the
/// deadline is detached/abandoned so the reaper (and helper slot) can move on.
const AUDIO_REAP_DEADLINE: Duration = Duration::from_secs(2);

/// Own both resources until actually retired. Poll rather than blocking the
/// caller, and retain the single helper slot if the OS/source is wedged.
fn reap_session_output(mut child: Option<Child>, mut pump: Option<JoinHandle<()>>) {
    let started = std::time::Instant::now();
    let mut warned = false;
    while child.is_some() || pump.is_some() {
        if let Some(c) = child.as_mut() {
            match c.try_wait() {
                Ok(Some(_)) => { child = None; }
                _ => { let _ = c.kill(); }
            }
        }
        if pump.as_ref().is_some_and(|p| p.is_finished()) {
            if let Some(p) = pump.take() { let _ = p.join(); }
        }
        if child.is_none() && pump.is_none() { break; }
        if !warned && started.elapsed() >= AUDIO_REAP_DEADLINE {
            let _ = writeln!(std::io::stderr(), "audio helper teardown stalled past deadline; detaching and releasing helper slot");
            warned = true;
        }
        if started.elapsed() >= AUDIO_REAP_DEADLINE {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn requested_backend() -> AudioBackend {
    match std::env::var(BACKEND_ENV) {
        Ok(v) if !v.trim().is_empty() => AudioBackend::parse(&v).unwrap_or(AudioBackend::Auto),
        _ => AudioBackend::Auto,
    }
}

pub fn is_helper_mode() -> bool {
    std::env::var_os(HELPER_MODE_ENV).is_some()
}

/// Dispatch the audio session helper if requested by CLI args.
/// Real receiver binaries must call this before normal radio/auth/bootstrap startup.
/// Returns `Some(exit_code)` if helper mode was requested and ran, `None` otherwise.
#[cfg(all(target_os = "linux", feature = "desktop"))]
pub fn dispatch_audio_helper_from_args<I, S>(args: I) -> Option<i32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if args
        .into_iter()
        .any(|s| s.as_ref() == "--audio-helper-session")
    {
        Some(run_audio_helper_session_from_env())
    } else {
        None
    }
}

/// Convenience: inspect process args and dispatch helper if requested.
#[cfg(all(target_os = "linux", feature = "desktop"))]
pub fn maybe_dispatch_audio_helper_from_env() -> Option<i32> {
    dispatch_audio_helper_from_args(std::env::args())
}

/// Discover a safe desktop-user session target. No secrets are read; only
/// uid/runtime dir metadata from env/filesystem is used.
#[cfg(target_os = "linux")]
pub fn discover_session_target() -> Result<SessionTarget, String> {
    use std::os::unix::fs::MetadataExt;

    let uid = if let Ok(v) = std::env::var(DESKTOP_UID_ENV) {
        parse_uid(&v).ok_or_else(|| format!("{DESKTOP_UID_ENV} is not a valid uid"))?
    } else if let Ok(v) = std::env::var("SUDO_UID") {
        parse_uid(&v).ok_or_else(|| "SUDO_UID is not a valid uid".to_string())?
    } else if let Ok(v) = std::env::var("PKEXEC_UID") {
        parse_uid(&v).ok_or_else(|| "PKEXEC_UID is not a valid uid".to_string())?
    } else {
        return Err("no desktop session target uid (set CATPLAY_DESKTOP_UID or run via sudo/pkexec)".to_string());
    };
    if uid == 0 {
        return Err("desktop session target uid 0 is unsafe; refusing session separation".to_string());
    }

    let runtime_dir = if let Ok(v) = std::env::var(XDG_RUNTIME_DIR_ENV) {
        let p = PathBuf::from(v);
        if p.as_os_str().is_empty() {
            return Err(format!("{XDG_RUNTIME_DIR_ENV} is empty"));
        }
        p
    } else {
        PathBuf::from(format!("/run/user/{uid}"))
    };

    let meta = std::fs::symlink_metadata(&runtime_dir).map_err(|e| format!("runtime dir {} unavailable: {e}", runtime_dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("runtime dir {} must not be a symlink", runtime_dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("runtime dir {} is not a directory", runtime_dir.display()));
    }
    // Basic safety: runtime dir should be owned by target uid (or root-created but user-owned).
    if meta.uid() != uid {
        return Err(format!(
            "runtime dir {} owned by uid {}, expected uid {}",
            runtime_dir.display(),
            meta.uid(),
            uid
        ));
    }

    let (gid, username) = resolve_account(uid)?;
    Ok(SessionTarget {
        uid,
        gid,
        runtime_dir,
        username: Some(username),
    })
}

/// Best-effort target for the current desktop user. Used for same-user
/// subprocess isolation (cancellable/bounded teardown) when not elevated.
#[cfg(target_os = "linux")]
pub fn current_session_target() -> Result<SessionTarget, String> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::geteuid() as u32 };
    if uid == 0 {
        return Err("current uid is root; use discover_session_target for session separation".into());
    }
    let runtime_dir = std::env::var(XDG_RUNTIME_DIR_ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    let meta = std::fs::symlink_metadata(&runtime_dir).map_err(|e| format!("runtime dir {} unavailable: {e}", runtime_dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("runtime dir {} is not a safe directory", runtime_dir.display()));
    }
    if meta.uid() != uid {
        return Err(format!("runtime dir {} not owned by uid {uid}", runtime_dir.display()));
    }
    let (gid, username) = resolve_account(uid)?;
    Ok(SessionTarget {
        uid,
        gid,
        runtime_dir,
        username: Some(username),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn current_session_target() -> Result<SessionTarget, String> {
    Err("desktop session separation is only supported on Linux".to_string())
}

#[cfg(not(target_os = "linux"))]
pub fn discover_session_target() -> Result<SessionTarget, String> {
    Err("desktop session separation is only supported on Linux".to_string())
}

#[cfg(target_os = "linux")]
fn parse_uid(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok()
}

#[cfg(target_os = "linux")]
fn resolve_account(uid: u32) -> Result<(u32, String), String> {
    // NSS lookups are performed in the parent, never in a post-fork hook.
    let mut capacity = 4096usize;
    loop {
        let mut buffer = vec![0u8; capacity];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let rc = unsafe { libc::getpwuid_r(uid, entry.as_mut_ptr(), buffer.as_mut_ptr().cast(), buffer.len(), &mut result) };
        if rc == libc::ERANGE && capacity < 1024 * 1024 {
            capacity *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return Err(format!("desktop account lookup failed for uid {uid} (status {rc})"));
        }
        let entry = unsafe { entry.assume_init() };
        if entry.pw_name.is_null() {
            return Err("desktop account has no name".into());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }
            .to_str()
            .map_err(|_| "desktop account name is not UTF-8")?
            .to_owned();
        return Ok((entry.pw_gid, name));
    }
}

#[cfg(target_os = "linux")]
fn mark_inherited_fds_cloexec() -> std::io::Result<()> {
    // Do not close the Rust Command exec-error pipe: it must survive until
    // exec succeeds, including reporting credential/exec failures.
    const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
    let ret = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) };
    if ret == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
const READY_MARKER: &[u8] = b"CATPLAY-AUDIO-READY\n";

#[cfg(target_os = "linux")]
fn wait_helper_ready(child: &mut Child, timeout: Duration) -> Result<(), String> {
    wait_helper_ready_cancellable(child, timeout, None)
}

/// Bounded readiness wait; `cancel` (if set) aborts early. Polls in small
/// slices so cancellation is responsive; always bounded by `timeout`.
#[cfg(target_os = "linux")]
fn wait_helper_ready_cancellable(child: &mut Child, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<(), String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("audio helper stdout unavailable")?;
    let deadline = std::time::Instant::now() + timeout;
    let mut marker = [0u8; READY_MARKER.len()];
    let mut received = 0;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("audio helper readiness cancelled".into());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("audio helper readiness timeout".into());
        }
        let mut fd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // poll in <=50ms slices so cancellation is responsive; still bounded.
        let millis = remaining.min(Duration::from_millis(50)).as_millis().clamp(1, i32::MAX as u128) as i32;
        let rc = unsafe { libc::poll(&mut fd, 1, millis) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("audio helper readiness poll: {err}"));
        }
        if rc == 0 {
            continue;
        }
        match stdout.read(&mut marker[received..]) {
            Ok(0) => return Err("audio helper exited before readiness".into()),
            Ok(n) => {
                received += n;
                if marker[..received] != READY_MARKER[..received] {
                    return Err("audio helper invalid readiness marker".into());
                }
                if received == READY_MARKER.len() {
                    return Ok(());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("audio helper readiness read: {err}")),
        }
    }
}

/// Resolve helper executable: `CATPLAY_AUDIO_HELPER_EXE` (trusted distinct
/// helper) or re-exec `current_exe`. Fails closed on unsafe paths.
#[cfg(target_os = "linux")]
fn resolve_helper_exe() -> Result<std::path::PathBuf, String> {
    if let Some(v) = std::env::var_os(HELPER_EXE_ENV) {
        let p = std::path::PathBuf::from(v);
        validate_trusted_helper_exe(&p)?;
        return Ok(p);
    }
    std::env::current_exe().map_err(|e| format!("resolve current exe: {e}"))
}

/// Trusted helper path checks: absolute, exists, regular non-symlink file,
/// not group/world-writable, owned by uid 0 or current euid, no `..`.
#[cfg(target_os = "linux")]
fn validate_trusted_helper_exe(p: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !p.is_absolute() {
        return Err(format!("helper exe {} must be absolute", p.display()));
    }
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(format!("helper exe {} must not contain '..'", p.display()));
    }
    no_symlink_ancestors(p)?;
    let meta = std::fs::symlink_metadata(p).map_err(|e| format!("helper exe {} unavailable: {e}", p.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("helper exe {} must not be a symlink", p.display()));
    }
    if !meta.is_file() {
        return Err(format!("helper exe {} is not a regular file", p.display()));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!("helper exe {} is group/world writable", p.display()));
    }
    let euid = unsafe { libc::geteuid() as u32 };
    if meta.uid() != 0 && meta.uid() != euid {
        return Err(format!("helper exe {} owner uid {} untrusted", p.display(), meta.uid()));
    }
    Ok(())
}

/// Reject any symlinked ancestor directory (anti path-replacement); does not
/// claim full TOCTOU-proof trust (combined with `no_new_privs` before exec).
#[cfg(target_os = "linux")]
fn no_symlink_ancestors(p: &std::path::Path) -> Result<(), String> {
    let mut cur = std::path::PathBuf::new();
    let mut comps = p.components().peekable();
    while let Some(c) = comps.next() {
        cur.push(c.as_os_str());
        if comps.peek().is_none() {
            break; // skip final component (checked separately, non-symlink file)
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!("ancestor {} is a symlink", cur.display())),
            Ok(_) => {}
            Err(_) => return Err(format!("ancestor {} unavailable", cur.display())),
        }
    }
    Ok(())
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn decide_backend(requested: AudioBackend, elevated: bool) -> AudioSessionDecision {
    let target = if matches!(requested, AudioBackend::Auto) && !elevated {
        Err("not elevated".to_string())
    } else {
        discover_session_target()
    };
    decide_backend_with(requested, elevated, target)
}

#[cfg(unix)]
pub fn is_elevated() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
pub fn is_elevated() -> bool {
    false
}

/// Spawns a session-helper child process that drops to the desktop user and
/// plays PCM read from its stdin. Returns a handle whose pump thread feeds
/// converted PCM from `source`.
#[cfg(target_os = "linux")]
pub fn spawn_session_output(
    source: Arc<dyn PresentationSource>,
    fmt: PcmFormat,
    dst: AudioSpec,
    target: &SessionTarget,
    helper_api: AudioBackend,
) -> Result<SessionOutput, String> {
    let session_epoch = source.audio_epoch(fmt.id);
    spawn_session_output_cancellable(source, fmt, dst, target, helper_api, session_epoch, None)
}

/// As [`spawn_session_output`], with a cancellation token checked before spawn
/// and during the bounded readiness wait; on cancel any helper is killed/flushed.
#[cfg(target_os = "linux")]
pub fn spawn_session_output_cancellable(
    _source: Arc<dyn PresentationSource>,
    fmt: PcmFormat,
    dst: AudioSpec,
    target: &SessionTarget,
    helper_api: AudioBackend,
    session_epoch: u64,
    cancel: Option<&AtomicBool>,
) -> Result<SessionOutput, String> {
    use std::os::unix::process::CommandExt;
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err("audio helper startup cancelled".into());
    }

    let elevated = is_elevated();
    let current_uid = unsafe { libc::geteuid() as u32 };
    if target.uid == 0 {
        return Err("desktop session target uid 0 is unsafe; refusing session helper".into());
    }
    if !elevated && target.uid != current_uid {
        return Err("session helper requires elevated parent when targeting another user".into());
    }
    let (gid, username) = resolve_account(target.uid)?;
    if gid != target.gid || target.username.as_deref() != Some(username.as_str()) {
        return Err("desktop account changed or target credentials do not match".into());
    }
    let exe = resolve_helper_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--audio-helper-session")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .env_clear();

    // Minimal safe env for normal desktop audio session discovery. No secrets.
    cmd.env(HELPER_MODE_ENV, "1")
        .env(HELPER_RATE_ENV, dst.rate.to_string())
        .env(HELPER_CHANNELS_ENV, dst.channels.to_string())
        .env(HELPER_API_ENV, helper_api.as_str())
        .env("XDG_RUNTIME_DIR", &target.runtime_dir)
        .env("PATH", "/usr/bin:/bin");

    if let Ok(lang) = std::env::var("LANG") {
        if !lang.is_empty() {
            cmd.env("LANG", lang);
        }
    }
    // Allow PipeWire/ALSA to find the normal user session sockets.
    let pw_sock = target.runtime_dir.join("pipewire-0");
    if pw_sock.exists() {
        cmd.env("PIPEWIRE_REMOTE", pw_sock);
    }
    let pulse_sock = target.runtime_dir.join("pulse/native");
    if pulse_sock.exists() {
        cmd.env("PULSE_SERVER", format!("unix:{}", pulse_sock.display()));
    }

    let drop_privs = elevated && target.uid != current_uid;
    let uid = target.uid;
    unsafe {
        cmd.pre_exec(move || {
            // Linux >= 5.11: fail closed when CLOEXEC marking is unsupported.
            // No NSS calls, allocations, or fabricated account names in child.
            mark_inherited_fds_cloexec()?;
            // no_new_privs before exec (and before priv drop): cannot regain privs.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if drop_privs {
                // The session socket is owned by the target uid; supplementary
                // device groups are not needed for session audio. Drop all groups.
                if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }

    let reaper = prepare_reaper(Some(HelperSlot::acquire()?))?;
    let child = cmd.spawn().map_err(|e| format!("spawn audio helper: {e}"))?;
    let mut output = SessionOutput {
        child: Some(child),
        reaper: Some(reaper),
        pump: None,
        failed: Arc::new(AtomicBool::new(false)),
        src_spec: AudioSpec::new(fmt.rate, fmt.channels),
        dst,
        session_epoch,
        dormant: true,
    };
    // All failure paths now transfer the child to the prestarted reaper.
    let child = output.child.as_mut().expect("new helper child");
    wait_helper_ready_cancellable(child, Duration::from_secs(2), cancel)?;
    if child.stdin.is_none() { return Err("audio helper stdin unavailable".into()); }
    Ok(output)
}

#[cfg(not(target_os = "linux"))]
pub fn spawn_session_output(
    _source: Arc<dyn PresentationSource>,
    _fmt: PcmFormat,
    _dst: AudioSpec,
    _target: &SessionTarget,
    _helper_api: AudioBackend,
) -> Result<SessionOutput, String> {
    Err("desktop session separation is only supported on Linux".to_string())
}

#[cfg(target_os = "linux")]
fn pump_loop(
    source: Arc<dyn PresentationSource>,
    fmt: PcmFormat,
    src_spec: AudioSpec,
    dst: AudioSpec,
    mut writer: std::process::ChildStdin,
    failed: Arc<AtomicBool>,
    session_epoch: u64,
) -> Result<(), String> {
    let mut converter = if src_spec == dst {
        None
    } else {
        Some(AudioConverter::new(src_spec, dst).map_err(|e| e.to_string())?)
    };

    let dst_channels = dst.channels as usize;
    let chunk_frames: usize = 512; // ~10.7ms at 48k
    let mut out = vec![0i16; chunk_frames * dst_channels];
    let mut bytes = vec![0u8; out.len() * 2];

    // Measured-clock pacing state (monotonic; no fixed overspeed margin).
    let rate = dst.rate.max(1) as u64;
    let start = std::time::Instant::now();
    let mut emitted_frames: u64 = 0;

    // Immutable session epoch fence across callbacks (review239): pump is bound
    // to the epoch it started with; any ownership change stops the pump (no
    // stale queued PCM) + resets converter; helper is killed/flushed on drop.
    // immutable ORIGINAL controller-tagged session epoch; not resampled here.
    let pump_epoch = session_epoch;

    while !failed.load(Ordering::Acquire) {
        // Re-check immutable session epoch BEFORE reading/output.
        if !source.speaker_output_owned() || source.audio_epoch(fmt.id) != pump_epoch || !source.audio_valid(fmt.id) {
            if let Some(conv) = converter.as_mut() { conv.reset(); }
            failed.store(true, Ordering::Release);
            return Err("audio ownership epoch changed; stop/flush pump".to_string());
        }
        out.fill(0);
        fill_output_i16(source.as_ref(), fmt, &mut converter, session_epoch, &mut out);
        // Re-check again BEFORE writing to helper (no stale queued PCM).
        if failed.load(Ordering::Acquire) || !source.speaker_output_owned() || source.audio_epoch(fmt.id) != pump_epoch || !source.audio_valid(fmt.id) {
            if let Some(conv) = converter.as_mut() { conv.reset(); }
            failed.store(true, Ordering::Release);
            return Err("audio ownership epoch changed before output; stop/flush pump".to_string());
        }
        for (i, s) in out.iter().enumerate() {
            let b = s.to_le_bytes();
            bytes[i * 2] = b[0];
            bytes[i * 2 + 1] = b[1];
        }
        match writer.write_all(&bytes) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                return Err("audio helper closed pipe".to_string());
            }
            Err(e) => return Err(format!("write pcm to helper: {e}")),
        }
        emitted_frames += chunk_frames as u64;
        // Measured-clock pacing (review229 P2): schedule each chunk against a
        // monotonic start; do NOT subtract a fixed margin per chunk. Write and
        // scheduling overhead is absorbed by sleeping only for remaining time.
        let target_nanos = emitted_frames.saturating_mul(1_000_000_000) / rate;
        let target = start + Duration::from_nanos(target_nanos);
        let now = std::time::Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        }
    }
    Ok(())
}

/// Fills `out` (interleaved i16, dst layout) from source, using converter when needed.
/// This mirrors PR95 presentation callback behavior but is usable from pump thread.
pub fn fill_output_i16(
    source: &dyn PresentationSource,
    fmt: PcmFormat,
    converter: &mut Option<AudioConverter>,
    session_epoch: u64,
    out: &mut [i16],
) {
    let _ = fill_output_i16_tracking(source, fmt, converter, session_epoch, out);
}

/// Tracked variant for device callbacks which must silence output produced in
/// earlier chunks when any chunk's read was refused. Returns `read_refused`.
pub(crate) fn fill_output_i16_tracking(
    source: &dyn PresentationSource,
    fmt: PcmFormat,
    converter: &mut Option<AudioConverter>,
    session_epoch: u64,
    out: &mut [i16],
) -> bool {
    let dst_channels = converter
        .as_ref()
        .map(|c| c.dst().channels as usize)
        .unwrap_or(fmt.channels as usize);
    if dst_channels == 0 || out.len() % dst_channels != 0 {
        out.fill(0);
        return false;
    }
    let id = fmt.id;
    // A device output belongs to exactly one ownership epoch. A revoked
    // callback must not adopt a later epoch, even if the format ID is unchanged.
    let epoch = session_epoch;
    if !source.speaker_output_owned() || source.audio_epoch(id) != epoch || !source.audio_valid(id)
        || source.audio_epoch(id) != epoch {
        invalidate_output(source, id, converter, out, epoch);
        return false;
    }
    let Some(conv) = converter.as_mut() else {
        let read_refused = !source.read_pcm_epoch(fmt.id, epoch, out);
        if read_refused
            || !source.speaker_output_owned()
            || source.audio_epoch(fmt.id) != epoch
            || !source.audio_valid(fmt.id)
        { out.fill(0); }
        else { apply_output_gain(out, source.playback_volume()); }
        return read_refused;
    };
    let dst_frames = out.len() / dst_channels;
    let mut produced = 0usize;
    let mut read_refused = false;
    while produced < dst_frames {
        let remaining = dst_frames - produced;
        let out_off = produced * dst_channels;
        let dst_slice = &mut out[out_off..];

        // Drain already-accepted carry before requesting new source frames.
        if conv.carry_frames() > 0 {
            let (accepted, got) = conv.convert_from_scratch(0, dst_slice);
            let _ = accepted;
            if got > 0 {
                produced += got;
                continue;
            }
        }

        let needed_new = conv.needed_new_frames_for(remaining);
        if needed_new == 0 {
            let (_, got) = conv.convert_from_scratch(0, dst_slice);
            if got == 0 {
                out[out_off..].fill(0);
                break;
            }
            produced += got;
            continue;
        }

        let src_channels = conv.src().channels as usize;
        let max_scratch_frames = conv.input_scratch_capacity_frames();
        let src_frames = needed_new.min(max_scratch_frames).max(1);
        let in_buf = conv.input_scratch_mut(src_frames);
        let actual_src_frames = in_buf.len() / src_channels.max(1);
        if actual_src_frames == 0 {
            out[out_off..].fill(0);
            break;
        }
        in_buf.fill(0);
        if !source.read_pcm_epoch(fmt.id, epoch, in_buf) {
            // Refused epoch-tagged read: never convert stale/partial input.
            // Reset resampler carry only when ownership actually changed;
            // deliberate lock contention must not discard converter state.
            // Output for this callback is silent; reset only when ownership
            // changed during it, never on mere contention.
            if !source.speaker_output_owned() || source.audio_epoch(id) != epoch || !source.audio_valid(id) {
                conv.reset();
            }
            read_refused = true;
            out[out_off..].fill(0);
            break;
        }
        let (accepted, got) = conv.convert_from_scratch(actual_src_frames, dst_slice);
        if got > 0 {
            produced += got;
            let _ = accepted;
            continue;
        }
        if accepted == 0 && conv.carry_frames() == 0 {
            out[out_off..].fill(0);
            break;
        }
    }
    // Recheck speaker permission + atomic epoch + validity before emitting.
    if !source.speaker_output_owned() || source.audio_epoch(id) != epoch || !source.audio_valid(id) {
        invalidate_output(source, id, converter, out, epoch);
    } else if read_refused {
        // Contention/refused reads produce silence for this callback, without
        // exposing partial or already-accepted output from earlier chunks.
        out.fill(0);
    } else {
        apply_output_gain(out, source.playback_volume());
    }
    read_refused
}

fn apply_output_gain(out: &mut [i16], volume: u8) {
    let gain = i32::from(volume.min(100));
    if gain == 100 { return; }
    for sample in out {
        *sample = ((i32::from(*sample) * gain) / 100) as i16;
    }
}

#[test]
fn output_gain_mute_and_scale() {
    let mut samples = [-32768, -1000, 1000, 32767];
    apply_output_gain(&mut samples, 50);
    assert_eq!(samples, [-16384, -500, 500, 16383]);
    apply_output_gain(&mut samples, 0);
    assert_eq!(samples, [0; 4]);
}

/// Zero output and reset resampler carry on invalidity / ownership change.
fn invalidate_output(_source: &dyn PresentationSource, _id: u64, converter: &mut Option<AudioConverter>, out: &mut [i16], _epoch: u64) {
    out.fill(0);
    if let Some(conv) = converter.as_mut() {
        conv.reset();
    }
}

/// Reassemble raw little-endian PCM into complete interleaved frames.
/// Pipes can split writes at any byte, including between stereo samples.
#[cfg(any(test, all(target_os = "linux", feature = "desktop")))]
struct PcmFrameDecoder {
    frame: [u8; 4],
    used: usize,
    frame_bytes: usize,
}

#[cfg(any(test, all(target_os = "linux", feature = "desktop")))]
impl PcmFrameDecoder {
    fn new(channels: u16) -> Result<Self, String> {
        if !matches!(channels, 1 | 2) {
            return Err("unsupported helper channel count".into());
        }
        Ok(Self {
            frame: [0; 4],
            used: 0,
            frame_bytes: usize::from(channels) * 2,
        })
    }

    fn decode(&mut self, bytes: &[u8], samples: &mut Vec<i16>) {
        samples.clear();
        for &byte in bytes {
            self.frame[self.used] = byte;
            self.used += 1;
            if self.used == self.frame_bytes {
                samples.extend(
                    self.frame[..self.frame_bytes]
                        .chunks_exact(2)
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]])),
                );
                self.used = 0;
            }
        }
    }

    fn complete(&self) -> bool {
        self.used == 0
    }
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
fn run_pulse_helper(rate: u32, channels: u16) -> Result<i32, String> {
    use std::io::Read;
    let mut pulse = crate::audio_pulse::PulseSimple::open(rate, channels, "catplay-desktop", "CatPlay audio")?;
    // Signal readiness after native PulseAudio stream is opened. After this point
    // we must not fall back to CPAL: stdout/stdin contract is committed.
    std::io::Write::write_all(&mut std::io::stdout(), READY_MARKER)
        .and_then(|_| std::io::Write::flush(&mut std::io::stdout()))
        .map_err(|e| format!("write readiness marker: {e}"))?;

    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 8192];
    let mut decoder = PcmFrameDecoder::new(channels)?;
    let mut samples: Vec<i16> = Vec::with_capacity(4098);
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => {
                if !decoder.complete() {
                    eprintln!("audio helper: incomplete PCM frame at EOF");
                    return Ok(12);
                }
                break;
            }
            Ok(n) => {
                decoder.decode(&buf[..n], &mut samples);
                if !samples.is_empty() {
                    if let Err(e) = pulse.write_i16(&samples) {
                        eprintln!("audio helper: pulse write failed after readiness: {e}");
                        return Ok(12);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("audio helper: pulse stdin read failed after readiness: {e}");
                return Ok(12);
            }
        }
    }
    let _ = pulse.drain();
    Ok(0)
}

/// Entry point for the session helper subprocess. Reads raw little-endian i16
/// PCM from stdin and plays it through CPAL on the desktop user's session.
/// Returns process exit code.
#[cfg(all(target_os = "linux", feature = "desktop"))]
pub fn run_audio_helper_session_from_env() -> i32 {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::collections::VecDeque;
    use std::io::Read;

    let rate = std::env::var(HELPER_RATE_ENV)
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|r| *r > 0);
    let channels = std::env::var(HELPER_CHANNELS_ENV)
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|c| *c == 1 || *c == 2);
    let (Some(rate), Some(channels)) = (rate, channels) else {
        eprintln!("audio helper: missing/invalid rate/channels");
        return 2;
    };

    let helper_api = std::env::var(HELPER_API_ENV).unwrap_or_else(|_| "auto".to_string());
    let prefer_pulse = !matches!(helper_api.as_str(), "cpal");
    let pulse_explicit = matches!(helper_api.as_str(), "pulse");
    if prefer_pulse {
        match run_pulse_helper(rate, channels) {
            Ok(code) => return code,
            Err(e) => {
                if pulse_explicit {
                    eprintln!("audio helper: native pulse backend unavailable: {e}");
                    return 11;
                }
                eprintln!("audio helper: native pulse backend unavailable ({e}); falling back to cpal");
            }
        }
    }

    let host = cpal::default_host();
    let device = match host.default_output_device() {
        Some(d) => d,
        None => {
            eprintln!("audio helper: no default output device in desktop session");
            return 3;
        }
    };
    let supported = match device.supported_output_configs() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("audio helper: supported_output_configs: {e}");
            return 4;
        }
    };
    let wanted_rate = cpal::SampleRate(rate);
    let mut best: Option<(i32, cpal::SupportedStreamConfig)> = None;
    for cfg in supported {
        if cfg.channels() != channels {
            continue;
        }
        if cfg.min_sample_rate() > wanted_rate || wanted_rate > cfg.max_sample_rate() {
            continue;
        }
        let score = match cfg.sample_format() {
            cpal::SampleFormat::I16 => 0,
            cpal::SampleFormat::F32 => 1,
            cpal::SampleFormat::U16 => 2,
            _ => continue,
        };
        if best.as_ref().is_none_or(|(b, _)| score < *b) {
            best = Some((score, cfg.with_sample_rate(wanted_rate)));
        }
    }
    let selected = match best {
        Some((_, c)) => c,
        None => {
            eprintln!("audio helper: no matching output config for {rate}Hz/{channels}ch");
            return 5;
        }
    };

    let config = selected.config();
    let format = selected.sample_format();
    let ring_capacity = (rate as usize / 10).max(480) * channels as usize; // ~100ms
    let ring = Arc::new(std::sync::Mutex::new(VecDeque::<i16>::with_capacity(ring_capacity)));
    let failed = Arc::new(AtomicBool::new(false));
    let cb_failed = failed.clone();

    let stream = match format {
        cpal::SampleFormat::I16 => {
            let ring_reader = ring.clone();
            let err_failed = failed.clone();
            device.build_output_stream(
                &config,
                move |out: &mut [i16], _| {
                    fill_from_ring_i16(&ring_reader, out, usize::from(channels));
                },
                move |e: cpal::StreamError| {
                    eprintln!("audio helper: stream error: {e}");
                    err_failed.store(true, Ordering::Release);
                },
                None,
            )
        }
        cpal::SampleFormat::F32 => {
            let ring_reader = ring.clone();
            let err_failed = failed.clone();
            let mut tmp = vec![0i16; 8192];
            device.build_output_stream(
                &config,
                move |out: &mut [f32], _| {
                    if tmp.len() < out.len() {
                        tmp.resize(out.len(), 0);
                    }
                    let buf = &mut tmp[..out.len()];
                    fill_from_ring_i16(&ring_reader, buf, usize::from(channels));
                    for (o, s) in out.iter_mut().zip(buf.iter()) {
                        *o = f32::from(*s) / 32768.0;
                    }
                },
                move |e: cpal::StreamError| {
                    eprintln!("audio helper: stream error: {e}");
                    err_failed.store(true, Ordering::Release);
                },
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let ring_reader = ring.clone();
            let err_failed = failed.clone();
            let mut tmp = vec![0i16; 8192];
            device.build_output_stream(
                &config,
                move |out: &mut [u16], _| {
                    if tmp.len() < out.len() {
                        tmp.resize(out.len(), 0);
                    }
                    let buf = &mut tmp[..out.len()];
                    fill_from_ring_i16(&ring_reader, buf, usize::from(channels));
                    for (o, s) in out.iter_mut().zip(buf.iter()) {
                        *o = (i32::from(*s) + 32768) as u16;
                    }
                },
                move |e: cpal::StreamError| {
                    eprintln!("audio helper: stream error: {e}");
                    err_failed.store(true, Ordering::Release);
                },
                None,
            )
        }
        _ => {
            eprintln!("audio helper: unsupported sample format");
            return 6;
        }
    };
    let stream = match stream {
        Ok(s) => s,
        Err(e) => {
            eprintln!("audio helper: build_output_stream: {e}");
            return 7;
        }
    };
    if let Err(e) = stream.play() {
        eprintln!("audio helper: play: {e}");
        return 8;
    }

    // Parent must not drain source PCM until the device has actually started.
    if failed.load(Ordering::Acquire) || std::io::stdout().write_all(READY_MARKER).is_err() || std::io::stdout().flush().is_err() {
        return 9;
    }

    // Read stdin into bounded ring. Stdin is raw PCM from parent pump.
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 4096];
    let mut decoder = match PcmFrameDecoder::new(channels) {
        Ok(decoder) => decoder,
        Err(_) => return 2,
    };
    let mut samples = Vec::with_capacity(2050);
    loop {
        if failed.load(Ordering::Acquire) || cb_failed.load(Ordering::Acquire) {
            return 9;
        }
        match stdin.read(&mut buf) {
            Ok(0) => {
                if !decoder.complete() {
                    return 10;
                }
                break;
            }
            Ok(n) => {
                decoder.decode(&buf[..n], &mut samples);
                push_ring_frames(&ring, ring_capacity, usize::from(channels), &samples);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("audio helper: stdin read: {e}");
                return 10;
            }
        }
    }
    // Drain: give stream a moment to play remaining buffered samples.
    std::thread::sleep(Duration::from_millis(100));
    drop(stream);
    0
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
fn fill_from_ring_i16(ring: &std::sync::Mutex<std::collections::VecDeque<i16>>, out: &mut [i16], channels: usize) {
    out.fill(0);
    let Ok(mut r) = ring.try_lock() else {
        return;
    };
    for frame in out.chunks_exact_mut(channels) {
        if r.len() < channels {
            break;
        }
        for sample in frame {
            *sample = r.pop_front().expect("complete frame");
        }
    }
}

#[cfg(any(test, all(target_os = "linux", feature = "desktop")))]
fn push_ring_frames(ring: &std::sync::Mutex<std::collections::VecDeque<i16>>, capacity: usize, channels: usize, samples: &[i16]) {
    if channels == 0 || capacity < channels {
        return;
    }
    let mut r = ring.lock().unwrap_or_else(|p| p.into_inner());
    for frame in samples.chunks_exact(channels) {
        while r.len() + channels > capacity {
            r.drain(..channels);
        }
        r.extend(frame.iter().copied());
    }
}

pub fn decide_backend_with(requested: AudioBackend, elevated: bool, target: Result<SessionTarget, String>) -> AudioSessionDecision {
    match requested {
        AudioBackend::Cpal => AudioSessionDecision {
            requested,
            effective: AudioBackend::Cpal,
            target: None,
            reason: "explicit cpal backend".to_string(),
        },
        AudioBackend::Pulse => {
            if elevated {
                match target {
                    Ok(target) => AudioSessionDecision {
                        requested,
                        effective: AudioBackend::Pulse,
                        target: Some(target),
                        reason: "explicit pulse backend; elevated process uses desktop-user session helper".to_string(),
                    },
                    Err(e) => AudioSessionDecision {
                        requested,
                        effective: AudioBackend::Pulse,
                        target: None,
                        reason: format!("pulse backend requested but session target unavailable: {e}"),
                    },
                }
            } else {
                AudioSessionDecision {
                    requested,
                    effective: AudioBackend::Pulse,
                    target: None,
                    reason: "explicit pulse backend (native libpulse-simple / PipeWire-Pulse compatible)".to_string(),
                }
            }
        }
        AudioBackend::Session => match target {
            Ok(target) => AudioSessionDecision {
                requested,
                effective: AudioBackend::Session,
                target: Some(target),
                reason: "explicit session backend (auto-selects pulse then cpal in helper)".to_string(),
            },
            Err(e) => AudioSessionDecision {
                requested,
                effective: AudioBackend::Session,
                target: None,
                reason: format!("session backend requested but target unavailable: {e}"),
            },
        },
        AudioBackend::Auto => {
            if elevated {
                match target {
                    Ok(target) => AudioSessionDecision {
                        requested,
                        effective: AudioBackend::Session,
                        target: Some(target),
                        reason: "elevated process; using desktop-user session helper (pulse preferred)".to_string(),
                    },
                    Err(e) => AudioSessionDecision {
                        requested,
                        effective: AudioBackend::Cpal,
                        target: None,
                        reason: format!("elevated process but no safe session target ({e}); falling back to cpal"),
                    },
                }
            } else {
                AudioSessionDecision {
                    requested,
                    effective: AudioBackend::Cpal,
                    target: None,
                    reason: "in-process cpal backend".to_string(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_target() -> SessionTarget {
        SessionTarget {
            uid: 1000,
            gid: 1000,
            runtime_dir: PathBuf::from("/run/user/1000"),
            username: Some("alice".to_string()),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cloexec_preserves_exec_error_pipe() {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("/nonexistent-catplay-audio-helper");
        unsafe {
            cmd.pre_exec(mark_inherited_fds_cloexec);
        }
        let err = cmd.spawn().expect_err("exec failure must reach parent");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cloexec_preserves_preexec_error_reporting() {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("/bin/true");
        unsafe {
            cmd.pre_exec(|| {
                mark_inherited_fds_cloexec()?;
                Err(std::io::Error::from_raw_os_error(libc::EPERM))
            });
        }
        let err = cmd.spawn().expect_err("pre-exec failure must reach parent");
        assert_eq!(err.raw_os_error(), Some(libc::EPERM));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn readiness_reports_success_exit_bad_marker_and_timeout() {
        for (script, expect_ok, timeout) in [
            ("printf 'CATPLAY-AUDIO-READY\\n'", true, Duration::from_secs(1)),
            ("printf CATPLAY-; printf 'AUDIO-READY\\n'", true, Duration::from_secs(1)),
            ("printf CATPLAY-; exec sleep 2", false, Duration::from_millis(25)),
            ("exit 3", false, Duration::from_secs(1)),
            ("printf X", false, Duration::from_secs(1)),
            ("exec sleep 2", false, Duration::from_millis(25)),
        ] {
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let result = wait_helper_ready(&mut child, timeout);
            terminate_child(&mut child);
            assert_eq!(result.is_ok(), expect_ok, "{script}: {result:?}");
        }
    }

    #[test]
    fn pcm_decoder_handles_every_split_and_partial_eof() {
        let input = [1i16, -2, 3, -4, 5, -6];
        let bytes: Vec<u8> = input.iter().flat_map(|x| x.to_le_bytes()).collect();
        for split in 0..=bytes.len() {
            let mut decoder = PcmFrameDecoder::new(2).unwrap();
            let mut out = Vec::new();
            decoder.decode(&bytes[..split], &mut out);
            assert_eq!(out.len() % 2, 0);
            let mut combined = out.clone();
            decoder.decode(&bytes[split..], &mut out);
            assert_eq!(out.len() % 2, 0);
            combined.extend_from_slice(&out);
            assert_eq!(combined, input);
            assert!(decoder.complete());
        }
        let mut decoder = PcmFrameDecoder::new(2).unwrap();
        let mut out = Vec::new();
        decoder.decode(&bytes[..3], &mut out);
        assert!(out.is_empty());
        assert!(!decoder.complete());
        decoder.decode(&bytes[3..4], &mut out);
        assert_eq!(out, [1, -2]);
        assert!(decoder.complete());
    }

    #[test]
    fn helper_ring_overflow_preserves_stereo_frames() {
        let ring = std::sync::Mutex::new(std::collections::VecDeque::new());
        push_ring_frames(&ring, 4, 2, &[1, 10, 2, 20, 3, 30]);
        assert_eq!(ring.into_inner().unwrap().into_iter().collect::<Vec<_>>(), [2, 20, 3, 30]);
    }

    #[test]
    fn parse_backend_names() {
        assert_eq!(AudioBackend::parse("auto"), Some(AudioBackend::Auto));
        assert_eq!(AudioBackend::parse("CPAL"), Some(AudioBackend::Cpal));
        assert_eq!(AudioBackend::parse("session"), Some(AudioBackend::Session));
        assert_eq!(AudioBackend::parse("session-helper"), Some(AudioBackend::Session));
        assert_eq!(AudioBackend::parse("pulse"), Some(AudioBackend::Pulse));
        assert_eq!(AudioBackend::parse("pipewire-pulse"), Some(AudioBackend::Pulse));
        assert_eq!(AudioBackend::parse("libpulse-simple"), Some(AudioBackend::Pulse));
        assert_eq!(AudioBackend::parse("nope"), None);
    }

    #[test]
    fn explicit_pulse_elevated_uses_session_target() {
        let d = decide_backend_with(AudioBackend::Pulse, true, Ok(sample_target()));
        assert_eq!(d.effective, AudioBackend::Pulse);
        assert!(d.target.is_some());
    }

    #[test]
    fn explicit_pulse_not_elevated_has_no_target() {
        let d = decide_backend_with(AudioBackend::Pulse, false, Err("not elevated".into()));
        assert_eq!(d.effective, AudioBackend::Pulse);
        assert!(d.target.is_none());
    }

    #[test]
    fn auto_elevated_uses_session_when_target_available() {
        let d = decide_backend_with(AudioBackend::Auto, true, Ok(sample_target()));
        assert_eq!(d.effective, AudioBackend::Session);
        assert_eq!(d.target.as_ref().unwrap().uid, 1000);
    }

    #[test]
    fn auto_elevated_falls_back_to_cpal_without_target() {
        let d = decide_backend_with(AudioBackend::Auto, true, Err("no uid".to_string()));
        assert_eq!(d.effective, AudioBackend::Cpal);
        assert!(d.reason.contains("falling back to cpal"));
    }

    #[test]
    fn explicit_session_reports_unavailable_target() {
        let d = decide_backend_with(AudioBackend::Session, false, Err("missing".to_string()));
        assert_eq!(d.effective, AudioBackend::Session);
        assert!(d.target.is_none());
        assert!(d.reason.contains("unavailable"));
    }

    #[test]
    fn explicit_cpal_wins() {
        let d = decide_backend_with(AudioBackend::Cpal, true, Ok(sample_target()));
        assert_eq!(d.effective, AudioBackend::Cpal);
        assert!(d.target.is_none());
    }

    #[test]
    fn auto_non_elevated_uses_cpal() {
        let d = decide_backend_with(AudioBackend::Auto, false, Ok(sample_target()));
        assert_eq!(d.effective, AudioBackend::Cpal);
    }


    // ---- review229: atomic ownership epoch + recheck + stop/flush + off-UI ----
    use std::sync::atomic::{AtomicU64, Ordering};
    use crate::{PcmFormat, PresentationSource};

    struct EpochSource {
        epoch: AtomicU64,
        valid: AtomicU64, // 1 = valid
        reads: AtomicU64,
        bump_on_read: bool,
    }
    impl PresentationSource for EpochSource {
        fn pop_video(&self) -> Option<(std::time::Instant, crate::Frame)> { None }
        fn is_current(&self, _: u64) -> bool { true }
        fn decoder_failed(&self, _: u64) {}
        fn send_touch(&self, _: u64, _: [u8; 5]) -> bool { false }
        fn audio_format(&self) -> Option<PcmFormat> { Some(PcmFormat { id: 1, rate: 48000, channels: 1 }) }
        fn read_pcm(&self, _id: u64, out: &mut [i16]) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            // emit a constant nonzero signal
            for s in out.iter_mut() { *s = 1000; }
            if self.bump_on_read {
                // simulate revoke/reacquire during the read
                self.epoch.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn read_pcm_epoch(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool {
            if self.audio_epoch(id) != epoch { out.fill(0); return false; }
            self.read_pcm(id, out);
            true
        }
        fn audio_valid(&self, _id: u64) -> bool { self.valid.load(Ordering::SeqCst) == 1 }
        fn audio_epoch(&self, _id: u64) -> u64 { self.epoch.load(Ordering::SeqCst) }
        fn display_size(&self) -> (u16, u16) { (1, 1) }
    }

    #[test]
    fn epoch_paired_with_read_invalidates_output_when_changed() {
        let src = EpochSource { epoch: AtomicU64::new(7), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: true };
        let mut conv: Option<AudioConverter> = None;
        let mut out = [0i16; 16];
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let fenced = src.audio_epoch(fmt.id);
        fill_output_i16(&src, fmt, &mut conv, fenced, &mut out);
        // ownership changed across read -> silence + reset
        assert!(out.iter().all(|&s| s == 0), "stale samples emitted: {out:?}");
        assert!(src.reads.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn epoch_stable_emits_samples() {
        let src = EpochSource { epoch: AtomicU64::new(3), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false };
        let mut conv: Option<AudioConverter> = None;
        let mut out = [0i16; 16];
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let fenced = src.audio_epoch(fmt.id);
        fill_output_i16(&src, fmt, &mut conv, fenced, &mut out);
        assert!(out.iter().all(|&s| s == 1000), "expected samples: {out:?}");
    }

    #[test]
    fn old_callback_never_reads_reacquired_epoch() {
        let src = EpochSource { epoch: AtomicU64::new(4), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false };
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        for mut converter in [None, Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(16000, 1)).unwrap())] {
            src.epoch.store(4, Ordering::SeqCst);
            let mut out = [0i16; 16];
            fill_output_i16(&src, fmt, &mut converter, 4, &mut out);
            let reads = src.reads.load(Ordering::SeqCst);
            src.epoch.store(5, Ordering::SeqCst);
            for _ in 0..2 {
                out.fill(99);
                fill_output_i16(&src, fmt, &mut converter, 4, &mut out);
                assert!(out.iter().all(|&v| v == 0));
                assert_eq!(src.reads.load(Ordering::SeqCst), reads);
            }
            fill_output_i16(&src, fmt, &mut converter, 5, &mut out);
            assert!(src.reads.load(Ordering::SeqCst) > reads);
        }
    }

    struct ReadRefusedAfterOneSource {
        reads: AtomicU64,
    }

    impl PresentationSource for ReadRefusedAfterOneSource {
        fn pop_video(&self) -> Option<(std::time::Instant, crate::Frame)> { None }
        fn is_current(&self, _: u64) -> bool { true }
        fn decoder_failed(&self, _: u64) {}
        fn send_touch(&self, _: u64, _: [u8; 5]) -> bool { false }
        fn audio_format(&self) -> Option<PcmFormat> { Some(PcmFormat { id: 1, rate: 48000, channels: 1 }) }
        fn read_pcm(&self, _id: u64, out: &mut [i16]) { out.fill(1000); }
        fn read_pcm_epoch(&self, _id: u64, _epoch: u64, out: &mut [i16]) -> bool {
            let call = self.reads.fetch_add(1, Ordering::SeqCst);
            if call == 0 { out.fill(1000); true }
            else { out.fill(0); false }
        }
        fn audio_valid(&self, _id: u64) -> bool { true }
        fn audio_epoch(&self, _id: u64) -> u64 { 1 }
        fn speaker_output_owned(&self) -> bool { true }
        fn display_size(&self) -> (u16, u16) { (1, 1) }
    }

    #[test]
    fn read_refused_after_accepted_chunk_silences_whole_callback_without_resetting_for_mere_contention() {
        let src = ReadRefusedAfterOneSource { reads: AtomicU64::new(0) };
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let mut converter = Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(48000, 1)).unwrap());
        let mut out = vec![99i16; 8192];
        assert!(fill_output_i16_tracking(&src, fmt, &mut converter, 1, &mut out));
        assert!(out.iter().all(|&v| v == 0));
        assert!(converter.is_some(), "mere read contention discarded converter");
    }

    #[test]
    fn concurrent_speaker_revocation_during_read_silences_whole_callback() {
        use std::sync::{Arc, Barrier, atomic::{AtomicBool, Ordering as AtomicOrdering}};

        struct BlockingSource {
            owned: Arc<AtomicBool>,
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
            fmt: PcmFormat,
        }
        impl PresentationSource for BlockingSource {
            fn pop_video(&self) -> Option<(std::time::Instant, crate::Frame)> { None }
            fn is_current(&self, _: u64) -> bool { true }
            fn decoder_failed(&self, _: u64) {}
            fn send_touch(&self, _: u64, _: [u8; 5]) -> bool { false }
            fn audio_format(&self) -> Option<PcmFormat> { Some(self.fmt) }
            fn read_pcm(&self, _id: u64, out: &mut [i16]) { out.fill(1234); }
            fn read_pcm_epoch(&self, _id: u64, _epoch: u64, out: &mut [i16]) -> bool {
                // Deterministic concurrency: the callback is provably inside
                // the read when the revoker clears permission.
                out.fill(1234);
                self.entered.wait();
                self.release.wait();
                true
            }
            fn audio_valid(&self, _id: u64) -> bool { true }
            fn audio_epoch(&self, _id: u64) -> u64 { 1 }
            fn speaker_output_owned(&self) -> bool { self.owned.load(AtomicOrdering::SeqCst) }
            fn display_size(&self) -> (u16, u16) { (1, 1) }
        }

        let owned = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let src = BlockingSource {
            owned: owned.clone(),
            entered: entered.clone(),
            release: release.clone(),
            fmt,
        };
        let revoker = std::thread::spawn(move || {
            entered.wait();
            owned.store(false, AtomicOrdering::SeqCst);
            release.wait();
        });
        let mut converter = Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(48000, 1)).unwrap());
        let mut out = [99i16; 16];
        fill_output_i16(&src, fmt, &mut converter, 1, &mut out);
        revoker.join().unwrap();
        assert!(out.iter().all(|&v| v == 0), "revocation during callback leaked output");
        assert_eq!(converter.as_ref().unwrap().carry_frames(), 0, "revocation retained converter carry");
    }

    struct CrossInstanceSource {
        marker: i16,
        epoch: AtomicU64,
        valid: AtomicU64,
        speaker_output_owned: AtomicU64,
        reads: AtomicU64,
    }

    impl CrossInstanceSource {
        fn new(marker: i16) -> Self {
            Self {
                marker,
                epoch: AtomicU64::new(1),
                valid: AtomicU64::new(1),
                speaker_output_owned: AtomicU64::new(0),
                reads: AtomicU64::new(0),
            }
        }
    }

    impl PresentationSource for CrossInstanceSource {
        fn pop_video(&self) -> Option<(std::time::Instant, crate::Frame)> { None }
        fn is_current(&self, _: u64) -> bool { true }
        fn decoder_failed(&self, _: u64) {}
        fn send_touch(&self, _: u64, _: [u8; 5]) -> bool { false }
        fn audio_format(&self) -> Option<PcmFormat> { Some(PcmFormat { id: 9, rate: 48000, channels: 1 }) }
        fn read_pcm(&self, _id: u64, out: &mut [i16]) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            out.fill(self.marker);
        }
        fn read_pcm_epoch(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool {
            if self.audio_epoch(id) != epoch || !self.audio_valid(id) { out.fill(0); return false; }
            self.read_pcm(id, out);
            true
        }
        fn audio_valid(&self, id: u64) -> bool { id == 9 && self.valid.load(Ordering::SeqCst) == 1 }
        fn audio_epoch(&self, _id: u64) -> u64 { self.epoch.load(Ordering::SeqCst) }
        fn speaker_output_owned(&self) -> bool { self.speaker_output_owned.load(Ordering::SeqCst) == 1 }
        fn display_size(&self) -> (u16, u16) { (1, 1) }
    }

    #[test]
    fn cross_instance_same_ids_epochs_and_stale_grants_stay_isolated() {
        let a = CrossInstanceSource::new(1111);
        let b = CrossInstanceSource::new(2222);
        let fmt = PcmFormat { id: 9, rate: 48000, channels: 1 };
        let mut converter = None;
        let mut out = [0i16; 16];
        // Both receivers intentionally expose overlapping numeric stream id,
        // epoch and format. Speaker permission itself is independent per grant.
        a.speaker_output_owned.store(1, Ordering::SeqCst);
        fill_output_i16(&a, fmt, &mut converter, 1, &mut out);
        assert!(out.iter().all(|&v| v == 1111));
        assert_eq!(a.reads.load(Ordering::SeqCst), 1);
        assert_eq!(b.reads.load(Ordering::SeqCst), 0);

        // Replacement receiver has identical numeric id + epoch. A loses its
        // independent grant, B receives its own; old A callbacks cannot read B.
        a.speaker_output_owned.store(0, Ordering::SeqCst);
        b.speaker_output_owned.store(1, Ordering::SeqCst);
        let a_reads = a.reads.load(Ordering::SeqCst);
        out.fill(99);
        fill_output_i16(&a, fmt, &mut converter, 1, &mut out); // stale A callback
        assert!(out.iter().all(|&v| v == 0));
        assert_eq!(a.reads.load(Ordering::SeqCst), a_reads);
        assert_eq!(b.reads.load(Ordering::SeqCst), 0, "old callback read replacement");

        // The actual B callback is separately tagged for B's own epoch and
        // reads only B; B does not inherit A's pending output/converter.
        let mut b_converter = None;
        fill_output_i16(&b, fmt, &mut b_converter, 1, &mut out);
        assert!(out.iter().all(|&v| v == 2222));
        assert_eq!(b.reads.load(Ordering::SeqCst), 1);

        // A/B/A: stale A grant cannot revive merely because numeric ids match.
        let b_reads = b.reads.load(Ordering::SeqCst);
        b.speaker_output_owned.store(0, Ordering::SeqCst);
        a.speaker_output_owned.store(1, Ordering::SeqCst);
        // In real replacement/regrant, receiver incarnation or local epoch
        // advances. Model that fence rather than relying on numeric id equality.
        a.epoch.fetch_add(1, Ordering::SeqCst);
        out.fill(99);
        fill_output_i16(&a, fmt, &mut converter, 1, &mut out); // old A callback
        assert!(out.iter().all(|&v| v == 0));
        assert_eq!(a.reads.load(Ordering::SeqCst), a_reads);
        assert_eq!(b.reads.load(Ordering::SeqCst), b_reads);
    }

    #[test]
    fn invalid_epoch_or_revoked_emits_silence() {
        let src = EpochSource { epoch: AtomicU64::new(3), valid: AtomicU64::new(0), reads: AtomicU64::new(0), bump_on_read: false };
        let mut conv: Option<AudioConverter> = Some(AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(16000, 1)).unwrap());
        let mut out = [9i16; 16];
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let fenced = src.audio_epoch(fmt.id);
        fill_output_i16(&src, fmt, &mut conv, fenced, &mut out);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trusted_helper_exe_rejects_unsafe_paths() {
        // non-absolute
        assert!(validate_trusted_helper_exe(std::path::Path::new("relative/x")).is_err());
        // parent-dir traversal
        assert!(validate_trusted_helper_exe(std::path::Path::new("/a/../b")).is_err());
        // missing
        assert!(validate_trusted_helper_exe(std::path::Path::new("/definitely/not/here-xyz")).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trusted_helper_exe_accepts_self_binary() {
        // Our own test binary is absolute, a regular non-symlink file, and
        // owned by the current euid; only group/world-writability depends on
        // the sandbox, so that is the single tolerated rejection reason.
        let me = std::env::current_exe().unwrap();
        assert!(me.is_absolute());
        assert!(no_symlink_ancestors(&me).is_ok(), "test binary has symlinked ancestors");
        let meta = std::fs::symlink_metadata(&me).unwrap();
        assert!(meta.is_file());
        assert!(!meta.file_type().is_symlink());
        match validate_trusted_helper_exe(&me) {
            Ok(()) => {}
            Err(e) => assert!(
                e.contains("group/world writable"),
                "unexpected trusted-path rejection: {e}"
            ),
        }
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    #[test]
    fn helper_dispatch_recognizes_flag_and_passes_through_normal() {
        // normal executable args -> no helper dispatch
        assert!(dispatch_audio_helper_from_args(["app", "--live", "hci0"]).is_none());
        assert!(dispatch_audio_helper_from_args(["app"]).is_none());
        // helper flag -> dispatched; with no rate/channels env it fails closed (2),
        // NOT a stub-exit-2 and NOT touching radio/auth. (helper mode returns early.)
        let r = dispatch_audio_helper_from_args(["app", "--audio-helper-session"]);
        assert_eq!(r, Some(2));
    }

    #[test]
    fn resampler_carry_reset_on_ownership_change() {
        // resampling 48k->16k builds FIR carry; an ownership change resets it
        // (no stale tail emitted) and output is silence.
        let conv = AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(16000, 1)).unwrap();
        let src = EpochSource { epoch: AtomicU64::new(1), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false };
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let mut conv_opt = Some(conv);
        let mut out = [0i16; 8];
        let fenced = src.audio_epoch(fmt.id);
        fill_output_i16(&src, fmt, &mut conv_opt, fenced, &mut out); // build carry
        // revoke
        src.valid.store(0, Ordering::SeqCst);
        let mut out2 = [9i16; 8];
        fill_output_i16(&src, fmt, &mut conv_opt, fenced, &mut out2);
        assert!(out2.iter().all(|&s| s == 0));
    }

    #[test]
    fn between_callback_revoke_reacquire_fences_converter() {
        // revoke/reacquire BETWEEN callbacks (before next call), while source is
        // valid again with a bumped epoch: retained fenced_epoch != current ->
        // converter reset, no stale carry emitted across the ownership change.
        let src = EpochSource { epoch: AtomicU64::new(1), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false };
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let conv = AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(16000, 1)).unwrap();
        let mut conv_opt = Some(conv);
        let fenced = src.audio_epoch(fmt.id);
        let mut out = [0i16; 8];
        fill_output_i16(&src, fmt, &mut conv_opt, fenced, &mut out); // build carry, fenced=1
        // revoke + reacquire between callbacks: epoch bumps, source valid again
        src.epoch.store(1 + 1, Ordering::SeqCst); // revoked...
        src.valid.store(0, Ordering::SeqCst);
        src.valid.store(1, Ordering::SeqCst); // reacquired, epoch now 2
        let mut out2 = [9i16; 8];
        fill_output_i16(&src, fmt, &mut conv_opt, fenced, &mut out2);
        // Old output must never adopt the new epoch.
        assert_eq!(fenced, 1, "old output remains bound to original epoch");
        assert!(out2.iter().all(|&s| s == 0));
        assert!(conv_opt.is_some());
    }

    // ---- review251: dormant output; real startup/pump handoff; no reads before acceptance ----
    #[cfg(target_os = "linux")]
    fn dormant_child_session(fmt: PcmFormat, dst: AudioSpec, session_epoch: u64) -> SessionOutput {
        use std::process::{Command, Stdio};
        let child = Command::new("/bin/true").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        SessionOutput {
            child: Some(child),
            reaper: Some(prepare_reaper(None).unwrap()),
            pump: None,
            failed: Arc::new(AtomicBool::new(false)),
            src_spec: AudioSpec::new(fmt.rate, fmt.channels),
            dst,
            session_epoch,
            dormant: true,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_startup_pump_handoff_no_reads_before_acceptance() {
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let src = std::sync::Arc::new(EpochSource { epoch: AtomicU64::new(9), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false });
        // construct DORMANT output; NO source reads before acceptance
        let mut out = dormant_child_session(fmt, AudioSpec::new(48000, 1), 9);
        assert!(out.dormant);
        assert!(out.pump.is_none());
        assert_eq!(src.reads.load(Ordering::SeqCst), 0, "no reads while dormant/pending");
        // controller matching acceptance -> activate with ORIGINAL tag epoch
        out.activate(&(src.clone() as std::sync::Arc<dyn PresentationSource>), fmt, 9).unwrap();
        assert!(!out.dormant);
        assert!(out.pump.is_some());
        // no reads occurred before acceptance
        // (reads may occur on pump after activation; we don't assert total)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn revoke_reacquire_between_ready_and_activation_kills_flushes_no_reads() {
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let src = std::sync::Arc::new(EpochSource { epoch: AtomicU64::new(9), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false });
        let mut out = dormant_child_session(fmt, AudioSpec::new(48000, 1), 9);
        // revoke + reacquire between ready and activation: epoch bumped, valid again
        src.epoch.store(10, Ordering::SeqCst);
        // original tag epoch 9 no longer matches -> kill/flush, no reads, no pump
        let r = out.activate(&(src.clone() as std::sync::Arc<dyn PresentationSource>), fmt, 9);
        assert!(r.is_err());
        assert_eq!(src.reads.load(Ordering::SeqCst), 0, "no reads on failed activation");
        assert!(out.pump.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancellation_before_activation_kills_flushes_no_reads() {
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let src = std::sync::Arc::new(EpochSource { epoch: AtomicU64::new(9), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false });
        let mut out = dormant_child_session(fmt, AudioSpec::new(48000, 1), 9);
        out.failed.store(true, Ordering::SeqCst); // cancelled
        let r = out.activate(&(src.clone() as std::sync::Arc<dyn PresentationSource>), fmt, 9);
        assert!(r.is_err());
        assert_eq!(src.reads.load(Ordering::SeqCst), 0);
        assert!(out.pump.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn activate_uses_original_tag_epoch_not_resampled() {
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let src = std::sync::Arc::new(EpochSource { epoch: AtomicU64::new(4), valid: AtomicU64::new(1), reads: AtomicU64::new(0), bump_on_read: false });
        let mut out = dormant_child_session(fmt, AudioSpec::new(48000, 1), 4);
        // caller passes ORIGINAL tag 4; source still 4 -> ok
        out.activate(&(src.clone() as std::sync::Arc<dyn PresentationSource>), fmt, 4).unwrap();
        // a DIFFERENT passed epoch != original tag while source==original tag fails
        let mut out2 = dormant_child_session(fmt, AudioSpec::new(48000, 1), 4);
        src.epoch.store(5, Ordering::SeqCst);
        assert!(out2.activate(&(src.clone() as std::sync::Arc<dyn PresentationSource>), fmt, 5).is_err());
    }

    // ---- review277: SessionOutput teardown must not block the caller ----
    #[cfg(target_os = "linux")]
    fn child_still_exists(pid: i32) -> bool {
        // kill(pid, 0) succeeds for a live or unreaped child and fails with ESRCH once reaped.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn drop_hands_teardown_to_reaper_without_blocking_caller() {
        use std::process::{Command, Stdio};
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        // Real child process that never exits on its own; no audio device involved.
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        // Injected fake pump: stalls until the test releases it, like a source read that never returns.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let pump = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let out = SessionOutput {
            child: Some(child),
            reaper: Some(prepare_reaper(None).unwrap()),
            pump: Some(pump),
            failed: Arc::new(AtomicBool::new(false)),
            src_spec: AudioSpec::new(fmt.rate, fmt.channels),
            dst: AudioSpec::new(48_000, 1),
            session_epoch: 1,
            dormant: false,
        };
        // Watchdog: a synchronous join would block Drop until this releases the pump,
        // so a reintroduced synchronous teardown fails the bounded-time check below.
        let watchdog = release_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            let _ = watchdog.send(());
        });

        let started = std::time::Instant::now();
        drop(out);
        let blocked_for = started.elapsed();
        assert!(blocked_for < Duration::from_secs(1), "SessionOutput drop blocked the caller for {blocked_for:?}");

        // Release the stalled pump. The reaper must then reap the killed child.
        let _ = release_tx.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while child_still_exists(pid) {
            assert!(std::time::Instant::now() < deadline, "helper child {pid} was not killed and reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retiring_pump_retains_single_helper_slot_until_finished() {
        let slot = HelperSlot::acquire().unwrap();
        let reaper = prepare_reaper(Some(slot)).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let pump = std::thread::spawn(move || { let _ = release_rx.recv(); });
        reaper.send((None, Some(pump))).unwrap();
        assert!(HelperSlot::acquire().is_err());
        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(slot) = HelperSlot::acquire() { drop(slot); break; }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hand_off_teardown_is_idempotent_and_drop_is_nonblocking() {
        let fmt = PcmFormat { id: 1, rate: 48000, channels: 1 };
        let mut out = dormant_child_session(fmt, AudioSpec::new(48000, 1), 1);
        let start = std::time::Instant::now();
        out.hand_off_teardown();
        out.hand_off_teardown(); // idempotent: no double kill/reap
        drop(out); // Drop must not block or re-reap
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
