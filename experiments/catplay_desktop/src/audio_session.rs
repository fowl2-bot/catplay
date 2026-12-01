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

#[derive(Debug)]
pub struct SessionOutput {
    child: Child,
    pump: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
}

impl SessionOutput {
    pub fn failed(&self) -> Arc<AtomicBool> {
        self.failed.clone()
    }
}

impl Drop for SessionOutput {
    fn drop(&mut self) {
        self.failed.store(true, Ordering::Release);
        // Kill/reap child first so a pump blocked in write_all unblocks with
        // BrokenPipe/EPIPE, then join pump for bounded cleanup.
        terminate_child(&mut self.child);
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}

#[cfg(target_os = "linux")]
pub struct PulseOutput {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    pump: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl PulseOutput {
    pub fn failed(&self) -> Arc<AtomicBool> {
        self.failed.clone()
    }
}

#[cfg(target_os = "linux")]
impl Drop for PulseOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.failed.store(true, Ordering::Release);
        // pa_simple_write/drain have no cancellation; joining can deadlock if
        // the pump is blocked in libpulse. Detach on drop: the thread observes
        // stop/failed on the next loop iteration and owns all resources.
        if let Some(_pump) = self.pump.take() {
            // Dropping JoinHandle detaches the thread.
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct PulseOutput {
    _private: (),
}

#[cfg(not(target_os = "linux"))]
impl PulseOutput {
    pub fn failed(&self) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(true))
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
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("audio helper readiness timeout".into());
        }
        let mut fd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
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
    use std::os::unix::process::CommandExt;

    if target.uid == 0 || !is_elevated() {
        return Err("session helper requires an elevated parent and non-root target".into());
    }
    let (gid, username) = resolve_account(target.uid)?;
    if gid != target.gid || target.username.as_deref() != Some(username.as_str()) {
        return Err("desktop account changed or target credentials do not match".into());
    }
    let exe = std::env::current_exe().map_err(|e| format!("resolve current exe: {e}"))?;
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

    let uid = target.uid;
    unsafe {
        cmd.pre_exec(move || {
            // Linux >= 5.11: fail closed when CLOEXEC marking is unsupported.
            // No NSS calls, allocations, or fabricated account names in child.
            mark_inherited_fds_cloexec()?;
            // The session socket is owned by the target uid; supplementary
            // device groups are not needed for session audio. Drop all groups.
            if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn audio helper: {e}"))?;
    if let Err(err) = wait_helper_ready(&mut child, Duration::from_secs(2)) {
        terminate_child(&mut child);
        return Err(err);
    }
    let Some(stdin) = child.stdin.take() else {
        terminate_child(&mut child);
        return Err("audio helper stdin unavailable".into());
    };

    let failed = Arc::new(AtomicBool::new(false));
    let pump_failed = failed.clone();
    let src_spec = AudioSpec::new(fmt.rate, fmt.channels);
    let pump = match std::thread::Builder::new()
        .name("catplay-audio-session-pump".to_string())
        .spawn(move || {
            if let Err(e) = pump_loop(source, fmt, src_spec, dst, stdin, pump_failed.clone()) {
                eprintln!("audio session helper pump stopped: {e}");
                pump_failed.store(true, Ordering::Release);
            }
        }) {
        Ok(pump) => pump,
        Err(err) => {
            terminate_child(&mut child);
            return Err(format!("spawn audio pump thread: {err}"));
        }
    };

    Ok(SessionOutput {
        child,
        pump: Some(pump),
        failed,
    })
}

#[cfg(target_os = "linux")]
pub fn spawn_pulse_output(source: Arc<dyn PresentationSource>, fmt: PcmFormat, dst: AudioSpec) -> Result<PulseOutput, String> {
    let mut pulse = crate::audio_pulse::PulseSimple::open(dst.rate, dst.channels, "catplay-desktop", "CatPlay audio")?;
    let failed = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let pump_failed = failed.clone();
    let pump_stop = stop.clone();
    let src_spec = AudioSpec::new(fmt.rate, fmt.channels);

    let pump = std::thread::Builder::new()
        .name("catplay-audio-pulse-pump".to_string())
        .spawn(move || {
            let mut converter = if src_spec == dst {
                None
            } else {
                match AudioConverter::new(src_spec, dst) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("audio pulse pump: converter init failed: {e}");
                        pump_failed.store(true, Ordering::Release);
                        return;
                    }
                }
            };
            let mut dst_buf = vec![0i16; 1024 * dst.channels as usize];
            while !pump_stop.load(Ordering::Acquire) && !pump_failed.load(Ordering::Acquire) {
                fill_output_i16(source.as_ref(), fmt, &mut converter, &mut dst_buf);
                if let Err(e) = pulse.write_i16(&dst_buf) {
                    eprintln!("audio pulse pump: write failed: {e}");
                    pump_failed.store(true, Ordering::Release);
                    break;
                }
            }
            let _ = pulse.drain();
        })
        .map_err(|e| format!("spawn pulse pump thread: {e}"))?;

    Ok(PulseOutput {
        stop,
        failed,
        pump: Some(pump),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn spawn_pulse_output(_source: Arc<dyn PresentationSource>, _fmt: PcmFormat, _dst: AudioSpec) -> Result<PulseOutput, String> {
    Err("native pulse backend is only supported on Linux".to_string())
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

    while !failed.load(Ordering::Acquire) {
        out.fill(0);
        fill_output_i16(source.as_ref(), fmt, &mut converter, &mut out);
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
        // Pace writes roughly to real time to keep bounded latency/queue.
        let sleep_us = (chunk_frames as u64 * 1_000_000) / dst.rate.max(1) as u64;
        std::thread::sleep(Duration::from_micros(sleep_us.saturating_sub(500).max(500)));
    }
    Ok(())
}

/// Fills `out` (interleaved i16, dst layout) from source, using converter when needed.
/// This mirrors PR95 presentation callback behavior but is usable from pump thread.
pub fn fill_output_i16(source: &dyn PresentationSource, fmt: PcmFormat, converter: &mut Option<AudioConverter>, out: &mut [i16]) {
    let dst_channels = converter
        .as_ref()
        .map(|c| c.dst().channels as usize)
        .unwrap_or(fmt.channels as usize);
    if dst_channels == 0 || out.len() % dst_channels != 0 {
        out.fill(0);
        return;
    }
    let Some(conv) = converter.as_mut() else {
        source.read_pcm(fmt.id, out);
        return;
    };
    let dst_frames = out.len() / dst_channels;
    let mut produced = 0usize;
    while produced < dst_frames {
        let remaining = dst_frames - produced;
        let want_src = conv.max_src_frames_for(remaining).max(1);
        let src_channels = conv.src().channels as usize;
        let max_scratch_frames = conv.input_scratch_capacity_frames();
        let src_frames = want_src.min(max_scratch_frames).max(1);
        let in_buf = conv.input_scratch_mut(src_frames);
        let actual_src_frames = in_buf.len() / src_channels.max(1);
        if actual_src_frames == 0 {
            for s in &mut out[produced * dst_channels..] {
                *s = 0;
            }
            break;
        }
        in_buf.fill(0);
        source.read_pcm(fmt.id, in_buf);
        let out_off = produced * dst_channels;
        let (consumed, got) = conv.convert_from_scratch(actual_src_frames, &mut out[out_off..]);
        if got == 0 {
            for s in &mut out[out_off..] {
                *s = 0;
            }
            break;
        }
        produced += got;
        if consumed == 0 && conv.input_scratch_capacity_frames() == 0 {
            for s in &mut out[produced * dst_channels..] {
                *s = 0;
            }
            break;
        }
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
        Ok(Self { frame: [0; 4], used: 0, frame_bytes: usize::from(channels) * 2 })
    }

    fn decode(&mut self, bytes: &[u8], samples: &mut Vec<i16>) {
        samples.clear();
        for &byte in bytes {
            self.frame[self.used] = byte;
            self.used += 1;
            if self.used == self.frame_bytes {
                samples.extend(self.frame[..self.frame_bytes].chunks_exact(2)
                    .map(|pair| i16::from_le_bytes([pair[0], pair[1]])));
                self.used = 0;
            }
        }
    }

    fn complete(&self) -> bool { self.used == 0 }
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
                if !decoder.complete() { return 10; }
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
    let Ok(mut r) = ring.try_lock() else { return; };
    for frame in out.chunks_exact_mut(channels) {
        if r.len() < channels { break; }
        for sample in frame {
            *sample = r.pop_front().expect("complete frame");
        }
    }
}

#[cfg(any(test, all(target_os = "linux", feature = "desktop")))]
fn push_ring_frames(
    ring: &std::sync::Mutex<std::collections::VecDeque<i16>>,
    capacity: usize,
    channels: usize,
    samples: &[i16],
) {
    if channels == 0 || capacity < channels { return; }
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
}
