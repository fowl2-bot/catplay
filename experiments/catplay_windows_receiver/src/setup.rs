//! First-run configuration. Only non-secret launch choices are persisted.
//! Live startup still uses the same CLI, preflight and logging paths.
use std::{error::Error, path::{Path, PathBuf}, time::{Duration, Instant}};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    managed_hotspot: bool,
    adapter: String,
    iface: String,
    ssid: String,
    mfi: String,
    state: String,
    phone_profile: Option<String>,
    microphone: bool,
    multitouch: bool,
    choose_phone: bool,
    all_paired: bool,
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        let state = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local")).join("CatPlay").join("receiver");
        Self {
            managed_hotspot: false,
            adapter: "default".into(), iface: "WiFi".into(), ssid: String::new(),
            mfi: home.join("catplay-certs").join("mfi").to_string_lossy().into_owned(),
            state: state.to_string_lossy().into_owned(),
            phone_profile: None,
            // Fresh setup enables the available input options the operator
            // asked for. Microphone stays fail-closed in builds without the
            // desktop-mic feature, and a saved explicit false always wins.
            microphone: cfg!(feature = "desktop-mic"),
            multitouch: true,
            choose_phone: false, all_paired: false,
        }
    }
}

impl Config {
    fn args(&self) -> Result<Vec<String>, Box<dyn Error>> {
        for (value, label) in [(&self.adapter, "Bluetooth adapter"), (&self.iface, "Network interface"),
            (&self.ssid, "Wi-Fi SSID"), (&self.mfi, "MFi directory"), (&self.state, "State directory")] {
            if value.trim().is_empty() || value.starts_with("--") || value.contains('\0') {
                return Err(format!("{label} is required and must be a valid value").into());
            }
        }
        if self.ssid.len() > 32 { return Err("Wi-Fi SSID exceeds 32 bytes".into()); }
        if !Path::new(&self.mfi).is_absolute() || !Path::new(&self.state).is_absolute() {
            return Err("MFi and state directories must be absolute paths".into());
        }
        let mut args = vec!["--live".into(), self.adapter.clone(), self.iface.clone(), self.ssid.clone(),
            "--local-mfi-dir".into(), self.mfi.clone(), "--state-dir".into(), self.state.clone(),
            if self.managed_hotspot { "--wifi-direct".into() } else { "--existing-lan".into() }];
        if !self.managed_hotspot {
        args.push("--gui-phone-picker".into());
        if let Some(ref profile) = self.phone_profile {
            let validated = crate::phone_profiles::validate_profile_name(profile)?;
            if !self.choose_phone && !self.all_paired {
                args.push("--phone".into());
                args.push(validated);
            }
        }
        if self.choose_phone { args.push("--choose-phone".into()); }
        if self.all_paired { args.push("--all-paired-peers".into()); }
        }
        if self.microphone { args.push("--microphone".into()); }
        if self.multitouch { args.push("--multitouch".into()); }
        super::parse_args(&args)?;
        Ok(args)
    }

    fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let v: serde_json::Value = serde_json::from_slice(&bytes)?;
        if v["version"].as_u64() != Some(1) { return Err("Unsupported setup configuration version".into()); }
        let string = |key: &str| -> Result<String, Box<dyn Error>> {
            Ok(v[key].as_str().ok_or_else(|| format!("Invalid setup field: {key}"))?.into())
        };
        let boolean = |key: &str| -> Result<bool, Box<dyn Error>> {
            v[key].as_bool().ok_or_else(|| format!("Invalid setup field: {key}").into())
        };
        let phone_profile = match v.get("phone_profile") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let raw = value.as_str().ok_or("Invalid setup field: phone_profile")?;
                Some(crate::phone_profiles::validate_profile_name(raw)?)
            }
        };
        let managed_hotspot = match v.get("managed_hotspot") {
            None => false,
            Some(value) => value.as_bool().ok_or("Invalid setup field: managed_hotspot")?,
        };
        Ok(Self { managed_hotspot, adapter: string("adapter")?, iface: string("iface")?, ssid: string("ssid")?,
            mfi: string("mfi")?, state: string("state")?, phone_profile,
            microphone: boolean("microphone")?, multitouch: boolean("multitouch")?,
            choose_phone: false, all_paired: false })
    }

    fn save(&self, path: &Path) -> Result<(), Box<dyn Error>> {
        let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1, "managed_hotspot": self.managed_hotspot, "adapter": self.adapter, "iface": self.iface, "ssid": self.ssid,
            "mfi": self.mfi, "state": self.state, "phone_profile": self.phone_profile,
            "microphone": self.microphone, "multitouch": self.multitouch,
        }))?;
        bytes.push(b'\n');
        catplay_desktop::settings::atomic_save(path, &bytes)?;
        Ok(())
    }
}

/// Child-process password environment for one network mode. The caller
/// removes both variables from the child environment first, then applies
/// exactly this plan, so the two modes' credentials can never cross: a
/// managed hotspot passphrase is only ever passed as
/// `CATPLAY_LAB_WIFI_PASSWORD` (and only when the operator typed one;
/// blank means the child generates/reuses the private-state passphrase),
/// while an existing-LAN passphrase is only ever passed as
/// `CATPLAY_LAN_WIFI_PASSWORD`. Passwords are never placed in argv.
fn launch_password_env(managed_hotspot: bool, password: &str) -> Vec<(&'static str, String)> {
    if managed_hotspot {
        if password.is_empty() {
            Vec::new()
        } else {
            vec![("CATPLAY_LAB_WIFI_PASSWORD", password.to_owned())]
        }
    } else {
        vec![("CATPLAY_LAN_WIFI_PASSWORD", password.to_owned())]
    }
}

/// Mode-specific readiness decisions for the setup dialog. Building a plan is
/// pure: it never enumerates a radio/adapter, reads a listener table, or
/// changes network state. Only an explicit Start may perform the remaining
/// live checks and AP setup.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModeReadiness {
    summary: &'static str,
    live_start_note: Option<&'static str>,
    listener: ReadinessListener,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadinessListener {
    /// Existing LAN: a read-only OS listener table probe may run.
    ProbeLan,
    /// Managed hotspot: no AP address exists until Start, so do not probe,
    /// bind, or reserve the port during readiness.
    ManagedApRequiresStart,
}

fn mode_readiness(managed_hotspot: bool) -> ModeReadiness {
    if managed_hotspot {
        ModeReadiness {
            summary: "Hotspot: no active Wi-Fi Direct GO; interface selector validated read-only against enumerated virtual adapters; AP/driver start requires Start.",
            live_start_note: Some("Phone pairing and AP association require live Start; no radio activation attempted."),
            listener: ReadinessListener::ManagedApRequiresStart,
        }
    } else {
        ModeReadiness {
            summary: "WLAN: OK (selected interface/SSID snapshot read).",
            live_start_note: None,
            listener: ReadinessListener::ProbeLan,
        }
    }
}

/// Persisted display filters for the log-viewer window.
///
/// This is deliberately separate from the receiver's producer logging preset
/// (the projection Settings "Logging" value or `CATPLAY_LOG_LEVEL`): those
/// control which records the receiver emits, while these only filter records
/// already present in the shared bounded ring.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ViewerState {
    level: catplay_desktop::diagnostics::Level,
    /// Empty means all components.
    component: String,
}

impl ViewerState {
    const VERSION: u64 = 1;

    fn from_json(bytes: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else { return Self::default(); };
        if value.get("version").and_then(|v| v.as_u64()) != Some(Self::VERSION) { return Self::default(); }
        let level = value.get("level").and_then(|v| v.as_str())
            .and_then(catplay_desktop::diagnostics::Level::parse).unwrap_or_default();
        let component = value.get("component").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        Self { level, component }
    }

    fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": Self::VERSION,
            "level": self.level.label(),
            "component": if self.component.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(self.component.clone()) },
        })).unwrap_or_default()
    }
}

/// One viewer row predicate: level, component and text search are independent
/// filters combined with AND. Search matches component or message text.
fn row_matches(record: &crate::log_server::Record, level: catplay_desktop::diagnostics::Level, component: &str, search: &str) -> bool {
    let level_ok = match level {
        catplay_desktop::diagnostics::Level::Normal => record.level == crate::log_server::Level::Normal,
        catplay_desktop::diagnostics::Level::Diagnostic => record.level != crate::log_server::Level::Trace,
        catplay_desktop::diagnostics::Level::Trace => true,
    };
    if !level_ok { return false; }
    if !component_matches(&record.component, component) { return false; }
    if search.is_empty() { return true; }
    let needle = search.to_ascii_lowercase();
    record.component.to_ascii_lowercase().contains(&needle) || record.message.to_ascii_lowercase().contains(&needle)
}

/// Component filter predicate. Empty means all components. A full name selects
/// exactly that category; a typed prefix narrows the family (for example
/// `wifi_direct` keeps phase/peer/error/cleanup) so the editable filter is
/// useful before the operator finishes typing.
fn component_matches(record_component: &str, filter: &str) -> bool {
    let filter = normalize_component_filter(filter);
    if filter.is_empty() { return true; }
    record_component.to_ascii_lowercase().starts_with(&filter.to_ascii_lowercase())
}

/// Normalize an editable component field. The `(all components)` entry is the
/// visible "no filter" choice; surrounding whitespace never becomes a filter.
fn normalize_component_filter(text: &str) -> String {
    let text = text.trim();
    if text.eq_ignore_ascii_case("(all components)") { String::new() } else { text.to_owned() }
}

/// Which viewer filter an edit-control notification applies. `EN_CHANGE`
/// (0x0300) and `CBN_EDITCHANGE` (0x0005) fire while the operator types, so
/// results refresh on every keystroke and never wait for blur or refocus;
/// `EN_SETFOCUS` (0x0100) is deliberately not a filter trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewerEdit {
    Search,
    Component,
    Ignore,
}

fn viewer_edit_action(notification: u32) -> ViewerEdit {
    match notification {
        0x0300 /*EN_CHANGE*/ => ViewerEdit::Search,
        0x0005 /*CBN_EDITCHANGE*/ | 0x0001 /*CBN_SELCHANGE*/ => ViewerEdit::Component,
        _ => ViewerEdit::Ignore,
    }
}

/// Sorted, unique component names observed in a ring snapshot. The combo box
/// only offers components that can actually match a retained row.
fn component_options<'a>(components: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = components.filter(|name| !name.is_empty()).map(str::to_owned).collect();
    names.sort();
    names.dedup();
    names
}

/// Bounded window for abnormal child-status polling failures. While the setup
/// window supervises the receiver child, a `try_wait` error must never wedge
/// the dialog in a permanently disabled state: stop is requested immediately
/// (the child sees EOF on the control pipe), the dialog waits within this
/// window, and then recovers to an idle, restart-capable state with an
/// actionable status instead of staying disabled forever.
pub(crate) const POLL_FAILURE_RECOVERY_WINDOW: Duration = Duration::from_secs(10);

/// Outcome of one child-status poll of the supervised receiver process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildPoll {
    Exited(bool),
    Running,
    Unavailable,
}

/// Bounded-recovery decision for one supervision tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildTick {
    Exited(bool),
    Running,
    /// Polling failed; stop was requested and the bounded window is open.
    Unconfirmed,
    /// Polling is still failing after the bounded window; recover the dialog.
    Unrecoverable,
}

#[derive(Debug, Default)]
pub(crate) struct ChildWatch {
    unavailable_since: Option<Instant>,
}

impl ChildWatch {
    pub(crate) fn tick(&mut self, poll: ChildPoll, now: Instant) -> ChildTick {
        match poll {
            ChildPoll::Exited(success) => { self.unavailable_since = None; ChildTick::Exited(success) }
            ChildPoll::Running => { self.unavailable_since = None; ChildTick::Running }
            ChildPoll::Unavailable => {
                let since = *self.unavailable_since.get_or_insert(now);
                if now.duration_since(since) >= POLL_FAILURE_RECOVERY_WINDOW {
                    ChildTick::Unrecoverable
                } else {
                    ChildTick::Unconfirmed
                }
            }
        }
    }
}

/// Availability of the setup actions, shared by the dialog buttons and the
/// tray menu so both surfaces offer the same operations in the same states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ActionState {
    pub(crate) running: bool,
    pub(crate) stopping: bool,
    pub(crate) preparing: bool,
    pub(crate) cancel_prepare: bool,
    pub(crate) closing: bool,
}

impl ActionState {
    pub(crate) fn can_start(self) -> bool { !self.running && !self.preparing && !self.closing }
    pub(crate) fn can_stop(self) -> bool {
        (self.running && !self.stopping) || (self.preparing && !self.cancel_prepare)
    }
    /// Reconnect needs a live receiver that is neither stopping nor being
    /// re-validated; the dialog's Reconnect button uses the same condition.
    pub(crate) fn can_reconnect(self) -> bool {
        self.running && !self.stopping && !self.preparing && !self.closing
    }
}

/// A queued switch may restart only after the old child exits successfully.
/// Cancellation and uncertain or failed shutdown discard the request.
#[derive(Default)]
struct PendingSwitch<T>(Option<T>);
impl<T> PendingSwitch<T> {
    fn queue(&mut self, target: T) { self.0 = Some(target); }
    fn cancel(&mut self) { self.0 = None; }
    fn exited(&mut self, success: bool, closing: bool) -> Option<T> {
        let target = self.0.take();
        if success && !closing { target } else { None }
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::{cell::{Cell, RefCell}, io::{Read, Write}, process::{Child, ChildStdin, Command, Stdio},
        sync::{Arc,Mutex,mpsc,atomic::{AtomicBool,Ordering}}, time::{Duration,Instant}};
    use crate::{control::{self,Phase}, tray};
    use windows::{core::PCWSTR, Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{self as win, DLGTEMPLATE},
    }};

    const ADAPTER: i32 = 100;
    const IFACE: i32 = 101;
    const SSID: i32 = 102;
    const MFI: i32 = 103;
    const STATE: i32 = 104;
    const PASSWORD: i32 = 105;
    const MIC: i32 = 106;
    const MULTI: i32 = 107;
    const CHOOSE: i32 = 108;
    const DETECT: i32 = 109;
    const ALL: i32 = 110;
    const PHONE_LIST: i32 = 111;
    const BROWSE_MFI: i32 = 112;
    const BROWSE_STATE: i32 = 113;
    const STOP: i32 = 114;
    const RECONNECT: i32 = 115;
    const STATUS: i32 = 116;
    const LOGS: i32 = 117;
    const LOG_TEXT: i32 = 118;
    const LOG_LEVEL: i32 = 119;
    const LOG_REFRESH: i32 = 120;
    const LOG_FOLDER: i32 = 121;
    const LOG_EXPORT: i32 = 122;
    const HIDE: i32 = 123;
    const LOGIN: i32 = 124;
    const SHOW: i32 = 125;
    const READINESS: i32 = 126;
    const PHONE_PROFILE: i32 = 127;
    const PICK_PROFILE: i32 = 128;
    const FORGET_PHONE: i32 = 129;
    const HOTSPOT: i32 = 130;
    const MODE_HELP: i32 = 131;
    const PASSWORD_HELP: i32 = 132;
    const PHONE_PREFERENCES: i32 = 133;
    static TASKBAR_CREATED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    const START: i32 = 1;
    const CANCEL: i32 = 2;
    const CHILD: u32 = 0x50000000; // WS_CHILD | WS_VISIBLE
    const TAB: u32 = 0x00010000;
    const EDIT: u32 = CHILD | TAB | 0x00800000 | 0x80; // border, auto horizontal scroll
    const CHECK: u32 = CHILD | TAB | 3; // BS_AUTOCHECKBOX
    const BUTTON: u32 = CHILD | TAB;
    const STATIC: u16 = 0x82;
    const EDIT_CLASS: u16 = 0x81;
    const BUTTON_CLASS: u16 = 0x80;
    const GROUP: u32 = CHILD | 0x7; // BS_GROUPBOX: a visual frame, never a tab stop.

    struct Launch {
        args: Vec<String>, password: String, managed_hotspot: bool,
        expected_peer: Option<u64>, fallback: Option<crate::fallback::Plan>,
    }

    enum Preflight {
        Check,
        Start(String, Option<u64>),
        ResumeFallback(String, crate::fallback::Plan),
    }

    enum Prepared {
        Checked(String),
        Launch(Config, Launch),
    }
    struct Running {
        child: Child, input: Option<ChildStdin>, phase: Arc<Mutex<Phase>>,
        stopping: Option<Instant>,
        password: String,
        fallback: Option<crate::fallback::Plan>,
        advertisement: Arc<Mutex<control::AdvertisementSample>>,
        show_control: Arc<AtomicBool>,
        ring: Arc<Mutex<crate::log_server::Ring>>,
        dirty: Arc<AtomicBool>,
        watch: super::ChildWatch,
    }
    fn redact_line(mut value: String, secrets: &[String]) -> String {
        for secret in secrets {
            if !secret.is_empty() { value = value.replace(secret, "[REDACTED]"); }
        }
        value
    }

    fn drain_supervisor_output<R: Read>(
        mut output: R,
        default_stream: crate::log_server::Stream,
        ring: Arc<Mutex<crate::log_server::Ring>>,
        dirty: Arc<AtomicBool>,
        phase: Arc<Mutex<Phase>>,
        advertisement: Arc<Mutex<control::AdvertisementSample>>,
        show: Arc<AtomicBool>,
        secrets: Arc<Vec<String>>,
    ) {
        let mut buf=[0u8;4096];
        let mut line=Vec::with_capacity(256);
        let mut oversized=false;
        loop {
            let n=match output.read(&mut buf){Ok(0)|Err(_)=>break,Ok(n)=>n};
            for &b in &buf[..n] {
                if b==b'\n' {
                    if oversized {
                        let record = crate::log_server::parse_emitted_line("[oversize line omitted]", 0, default_stream);
                        if let Ok(mut ring)=ring.lock() { ring.push(record); }
                        dirty.store(true,Ordering::Release);
                    } else {
                        let text=String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned();
                        let mut record = if text.starts_with('{') {
                            crate::log_server::Record::from_json_line(&text)
                        } else { None };
                        if record.is_none() {
                            // Plain stderr/supervisor line: redact before it enters the ring.
                            let redacted = redact_line(text, secrets.as_slice());
                            record = Some(crate::log_server::parse_emitted_line(&redacted, 0, default_stream));
                        }
                        if let Some(record)=record {
                            let control_msg = record.message.clone();
                            if control_msg == "RECEIVER_CONTROL=show" {
                                show.store(true,Ordering::Release);
                            }
                            if let Ok(mut state)=phase.lock() {
                                *state=control::phase(control_msg.as_bytes(),*state);
                            }
                            if let Ok(mut sample)=advertisement.lock() {
                                sample.update(control_msg.as_bytes(),Instant::now());
                            }
                            if let Ok(mut ring)=ring.lock() { ring.push(record); }
                            dirty.store(true,Ordering::Release);
                        }
                    }
                    line.clear();oversized=false;
                } else if !oversized && line.len() < 64 * 1024 { line.push(b); }
                else { oversized=true; line.clear(); }
            }
        }
        if oversized || !line.is_empty() {
            let value = if oversized {
                "[oversize line omitted]".to_owned()
            } else {
                redact_line(String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned(), secrets.as_slice())
            };
            let record = crate::log_server::parse_emitted_line(&value, 0, default_stream);
            let control_msg = record.message.clone();
            if control_msg == "RECEIVER_CONTROL=show" { show.store(true,Ordering::Release); }
            if let Ok(mut state)=phase.lock() { *state=control::phase(control_msg.as_bytes(),*state); }
            if let Ok(mut sample)=advertisement.lock() { sample.update(control_msg.as_bytes(),Instant::now()); }
            if let Ok(mut ring)=ring.lock() { ring.push(record); }
            dirty.store(true,Ordering::Release);
        }
    }

    impl Running {
        fn spawn(launch: Launch, ring: Arc<Mutex<crate::log_server::Ring>>, dirty: Arc<AtomicBool>)->Result<Self,Box<dyn Error>> {
            #[cfg(windows)]
            use std::os::windows::process::CommandExt;
            let mut secrets: Vec<String> = ["CATPLAY_LAN_WIFI_PASSWORD","CATPLAY_LAB_WIFI_PASSWORD"]
                .iter().filter_map(|k| std::env::var(k).ok()).filter(|v| !v.is_empty()).collect();
            if !launch.password.is_empty() { secrets.push(launch.password.clone()); }
            secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
            let secrets = Arc::new(secrets);
            let mut cmd=Command::new(std::env::current_exe()?);
            cmd.env_remove("CATPLAY_LAN_WIFI_PASSWORD")
                .env_remove("CATPLAY_LAB_WIFI_PASSWORD");
            for (key, value) in super::launch_password_env(launch.managed_hotspot, &launch.password) {
                cmd.env(key, value);
            }
            cmd.env_remove(control::EXPECTED_PEER)
                .env_remove(control::EXPECTED_PROFILE_ID)
                .env_remove(control::FALLBACK_ENABLED);
            if let Some(plan)=&launch.fallback {
                cmd.env(control::EXPECTED_PROFILE_ID, &plan.current().id);
                if plan.has_next() { cmd.env(control::FALLBACK_ENABLED, "1"); }
            }
            if let Some(peer)=launch.expected_peer {
                cmd.env(control::EXPECTED_PEER,peer.to_string());
            }
            cmd.args(launch.args)
                .env(control::ENABLED,"1")
                .env("CATPLAY_LOG_FRAMED","1")
                .env_remove("CATPLAY_NATIVE_LOG_CHILD")
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(windows)]
            cmd.creation_flags(crate::launcher::CREATE_NO_WINDOW);
            let mut child=cmd.spawn()?;
            let input=child.stdin.take();
            let output=child.stdout.take().ok_or("Missing receiver output pipe")?;
            let stderr=child.stderr.take().ok_or("Missing receiver stderr pipe")?;
            let phase=Arc::new(Mutex::new(Phase::Starting));
            let advertisement=Arc::new(Mutex::new(control::AdvertisementSample::default()));
            let show_control=Arc::new(AtomicBool::new(false));
            // Drain supervisor stdout (framed JSON) and stderr (plain/redacted) into the
            // same bounded ring so startup/log-open/child failures are visible in the GUI.
            {
                let ring_sink=ring.clone();
                let dirty_sink=dirty.clone();
                let phase_sink=phase.clone();
                let advertisement_sink=advertisement.clone();
                let show_sink=show_control.clone();
                let secrets_sink=secrets.clone();
                std::thread::Builder::new().name("catplay-supervisor-out".into()).spawn(move|| {
                    drain_supervisor_output(output, crate::log_server::Stream::Stdout, ring_sink, dirty_sink, phase_sink, advertisement_sink, show_sink, secrets_sink);
                }).map_err(|e| format!("start supervisor stdout drain thread: {e}"))?;
            }
            {
                let ring_sink=ring.clone();
                let dirty_sink=dirty.clone();
                let phase_sink=phase.clone();
                let advertisement_sink=advertisement.clone();
                let show_sink=show_control.clone();
                let secrets_sink=secrets.clone();
                std::thread::Builder::new().name("catplay-supervisor-err".into()).spawn(move|| {
                    drain_supervisor_output(stderr, crate::log_server::Stream::Stderr, ring_sink, dirty_sink, phase_sink, advertisement_sink, show_sink, secrets_sink);
                }).map_err(|e| format!("start supervisor stderr drain thread: {e}"))?;
            }
            Ok(Self{child,input,phase,stopping:None,password:launch.password,fallback:launch.fallback,advertisement,show_control,ring,dirty,watch:super::ChildWatch::default()})
        }
        fn stop(&mut self) {
            if let Some(plan)=self.fallback.as_mut() { plan.cancel(); }
            if self.stopping.is_none() {
                // EOF is the shutdown request; no blocking write on UI thread.
                self.input.take();
                self.stopping=Some(Instant::now());
            }
        }
        fn reconnect(&mut self)->std::io::Result<()> {
            if let Some(plan)=self.fallback.as_mut() { plan.cancel(); }
            let input=self.input.as_mut().ok_or_else(||std::io::Error::other("Receiver is stopping"))?;
            input.write_all(b"R")?;
            if let Ok(mut sample)=self.advertisement.lock() { sample.clear(); }
            if let Ok(mut phase) = self.phase.lock() {
                if *phase != Phase::WaitingTrustedLan { *phase = Phase::Starting; }
            }
            Ok(())
        }
    }
    struct Dialog {
        config: Config, path: PathBuf, running: Option<Running>, closing: bool,
        preparing: Option<mpsc::Receiver<Result<Prepared,String>>>,
        cancel_prepare:bool,
        pending_switch: PendingSwitch<(String, String, u64)>,
        tray_status: Option<&'static str>,
        log_ring: Arc<Mutex<crate::log_server::Ring>>,
        log_dirty: Arc<AtomicBool>,
    }
    thread_local! {
        static CURRENT: RefCell<Option<Dialog>> = const { RefCell::new(None) };
        static NESTED_MODAL: Cell<bool> = const { Cell::new(false) };
    }

    struct ModalGuard(bool);
    impl ModalGuard {
        fn enter(active: bool) -> Self {
            if active {
                NESTED_MODAL.with(|m| m.set(true));
            }
            Self(active)
        }
    }
    impl Drop for ModalGuard {
        fn drop(&mut self) {
            if self.0 {
                NESTED_MODAL.with(|m| m.set(false));
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
    fn dword(v: &mut Vec<u16>, x: u32) { v.extend([x as u16, (x >> 16) as u16]); }
    fn control(v: &mut Vec<u16>, id: i32, class: u16, style: u32, rect: [u16;4], text: &str) {
        if v.len() % 2 != 0 { v.push(0); }
        dword(v, style); dword(v, 0); v.extend(rect); v.push(id as u16);
        v.extend([0xffff, class]); v.extend(wide(text)); v.push(0);
    }
    fn control_named(v: &mut Vec<u16>, id: i32, class: &str, style: u32, rect: [u16;4], text: &str) {
        if v.len() % 2 != 0 { v.push(0); }
        dword(v, style); dword(v, 0); v.extend(rect); v.push(id as u16);
        v.extend(wide(class)); v.extend(wide(text)); v.push(0);
    }
    // Standard Win32 DLGTEMPLATE followed by DWORD-aligned DLGITEMTEMPLATE
    // records. Vec<u32> ensures the required base alignment.
    fn template() -> Vec<u32> {
        let mut v = Vec::new();
        // Popup dialog with caption/sysmenu/minimize box. Minimize keeps the
        // receiver in the taskbar (no hidden process); close quits cleanly.
        dword(&mut v, 0x80ca00c0 | 0x0800); // popup, caption, sysmenu, minimize box, modal frame, set font, center
        dword(&mut v, 0);
        v.extend([0, 0, 0, 365, 358]); // item count filled below
        v.extend([0, 0]); v.extend(wide("CatPlay - Receiver control"));
        v.push(9); v.extend(wide("Segoe UI"));
        let mut count = 0;
        let mut item = |id, class, style, rect, text| {
            control(&mut v, id, class, style, rect, text); count += 1;
        };
        // Status first: a two-line wrapping STATIC so long receiver phases are
        // readable instead of being clipped in a single fixed line.
        item(STATUS,STATIC,CHILD,[10,4,345,20],"Stopped. Ready to configure.");

        // Phone: every phone choice (profile, saved picker, choose/all,
        // forget, preferences) in one group instead of three separate areas.
        item(-1,BUTTON_CLASS,GROUP,[10,27,345,84],"Phone");
        item(-1, STATIC, CHILD, [10,38,102,13], "Phone profile (optional)");
        item(PHONE_PROFILE,EDIT_CLASS,EDIT,[116,35,168,17],"");
        item(PICK_PROFILE,BUTTON_CLASS,BUTTON,[288,35,67,17],"Saved...");
        item(CHOOSE,BUTTON_CLASS,CHECK,[10,56,345,14],"Choose a different paired phone");
        item(ALL,BUTTON_CLASS,CHECK,[10,72,345,14],"Show all paired devices (if iPhone is not listed)");
        item(FORGET_PHONE,BUTTON_CLASS,BUTTON,[10,90,95,15],"Forget phone");
        item(PHONE_PREFERENCES,BUTTON_CLASS,BUTTON,[110,90,133,15],"Phone preferences...");

        // Network: everyday SSID/password with their help text adjacent;
        // hotspot mode stays first because it swaps the fields below it.
        item(-1,BUTTON_CLASS,GROUP,[10,114,345,90],"Network");
        item(HOTSPOT,BUTTON_CLASS,CHECK,[10,123,250,14],"Managed Wi-Fi Direct hotspot (experimental)");
        item(MODE_HELP, STATIC, CHILD, [10,138,345,10], "Existing LAN: use the same trusted Wi-Fi network.");
        item(-1, STATIC, CHILD, [10,154,102,13], "Wi-Fi network (SSID)");
        item(SSID, EDIT_CLASS, EDIT, [116,151,168,17], "");
        item(DETECT,BUTTON_CLASS,BUTTON,[288,151,67,17],"Detect Wi-Fi");
        item(-1, STATIC, CHILD, [10,173,102,13], "Wi-Fi password (optional)");
        item(PASSWORD, EDIT_CLASS, EDIT | 0x20, [116,170,239,17], "");
        item(PASSWORD_HELP,STATIC,CHILD,[10,189,345,12],"Leave password blank to use the saved Windows WLAN passphrase.");

        // Input: launch-time consent/defaults, unchanged ids and defaults.
        item(-1,BUTTON_CLASS,GROUP,[10,207,345,26],"Input");
        item(MIC,BUTTON_CLASS,CHECK | if cfg!(feature="desktop-mic") {0} else {0x08000000},[10,217,165,14],"Enable microphone (calls / Siri)");
        item(MULTI,BUTTON_CLASS,CHECK,[183,217,172,14],"Experimental multitouch");

        // Advanced: file-system and adapter selection, out of the everyday path.
        item(-1,BUTTON_CLASS,GROUP,[10,236,345,83],"Advanced");
        for (i,(id,label)) in [(ADAPTER,"Bluetooth adapter"),(IFACE,"Network interface"),
            (MFI,"MFi credential directory"),(STATE,"Receiver state directory")].into_iter().enumerate() {
            let y = 246 + 18*i as u16;
            item(-1, STATIC, CHILD, [10,y+3,102,13], label);
            item(id, EDIT_CLASS, EDIT,
                [116,y,if [IFACE,MFI,STATE].contains(&id) {168} else {239},17], "");
        }
        item(BROWSE_MFI,BUTTON_CLASS,BUTTON,[288,282,67,17],"Browse...");
        item(BROWSE_STATE,BUTTON_CLASS,BUTTON,[288,300,67,17],"Browse...");

        // Actions: explicit start/stop/reconnect, then secondary actions.
        item(START,BUTTON_CLASS,BUTTON|1,[10,321,85,14],"Save and connect");
        item(STOP,BUTTON_CLASS,BUTTON|0x08000000,[100,321,65,14],"Disconnect");
        item(RECONNECT,BUTTON_CLASS,BUTTON|0x08000000,[170,321,80,14],"Reconnect");
        item(LOGS,BUTTON_CLASS,BUTTON,[254,321,49,14],"Logs");
        item(CANCEL,BUTTON_CLASS,BUTTON,[307,321,48,14],"Quit");
        item(READINESS,BUTTON_CLASS,BUTTON,[10,338,100,14],"Check readiness");
        item(HIDE,BUTTON_CLASS,BUTTON,[115,338,85,14],"Minimize");
        item(LOGIN,BUTTON_CLASS,CHECK,[205,338,150,14],"Open CatPlay at Windows login");
        drop(item);
        v[4] = count;
        if v.len()%2!=0 {v.push(0);}
        v.chunks_exact(2).map(|w| u32::from(w[0]) | (u32::from(w[1])<<16)).collect()
    }

    fn set(h: HWND, id: i32, value: &str) {
        let value = wide(value);
        unsafe { let _ = win::SetDlgItemTextW(h,id,PCWSTR(value.as_ptr())); }
    }
    fn get(h: HWND, id: i32) -> Result<String, Box<dyn Error>> {
        unsafe {
            let child = win::GetDlgItem(h,id)?;
            let len = win::GetWindowTextLengthW(child);
            if !(0..=32767).contains(&len) { return Err("Setup field too long".into()); }
            let mut buf = vec![0u16; len as usize+1];
            let n = win::GetDlgItemTextW(h,id,&mut buf) as usize;
            Ok(String::from_utf16(&buf[..n])?)
        }
    }
    fn checked(h: HWND, id: i32) -> bool {
        unsafe { win::GetDlgItem(h,id).ok().is_some_and(|c|
            win::SendMessageW(c,0x00f0,WPARAM(0),LPARAM(0)).0==1) }
    }
    fn check(h: HWND,id:i32,on:bool) {
        unsafe { if let Ok(c)=win::GetDlgItem(h,id) { win::SendMessageW(c,0x00f1,WPARAM(on as usize),LPARAM(0)); } }
    }
    fn alert(h: HWND, msg: &str) {
        let msg=wide(msg); let caption=wide("CatPlay setup");
        unsafe { win::MessageBoxW(h,PCWSTR(msg.as_ptr()),PCWSTR(caption.as_ptr()),win::MB_OK|win::MB_ICONWARNING); }
    }
    fn state_paths_from_field(
        h: HWND,
    ) -> Result<catplay_carplay_rx_gadget::WirelessIdentityPaths, Box<dyn Error>> {
        let state = get(h, STATE)?;
        let trimmed = state.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") || trimmed.contains('\0') {
            return Err("Receiver state directory is required".into());
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err("Receiver state directory must be an absolute path".into());
        }
        Ok(catplay_carplay_rx_gadget::WirelessIdentityPaths::new(path))
    }

    fn collect(h: HWND) -> Result<Config, Box<dyn Error>> {
        let managed_hotspot = checked(h, HOTSPOT);
        let choose_phone = !managed_hotspot && checked(h, CHOOSE);
        let all_paired = !managed_hotspot && checked(h, ALL);
        let raw_profile = get(h, PHONE_PROFILE)?;
        let phone_profile = if choose_phone || all_paired || raw_profile.trim().is_empty() {
            None
        } else {
            Some(crate::phone_profiles::validate_profile_name(&raw_profile)?)
        };
        Ok(Config {
            managed_hotspot,
            adapter: get(h, ADAPTER)?,
            iface: get(h, IFACE)?,
            ssid: get(h, SSID)?,
            mfi: get(h, MFI)?,
            state: get(h, STATE)?,
            phone_profile,
            microphone: checked(h, MIC),
            multitouch: checked(h, MULTI),
            choose_phone,
            all_paired,
        })
    }

    fn readiness_report(c: &Config) -> Vec<String> {
        let mut lines = Vec::new();
        let mode = super::mode_readiness(c.managed_hotspot);
        lines.push("Readiness checks (non-invasive; no radio/network changes, no microphone capture, no port reservation):".into());

        // WLAN/signer/phone are validated by prepare() before this report is built.
        lines.push(mode.summary.into());
        lines.push("Local signer: OK (MFi credentials readable).".into());

        // Audio output endpoint (enumeration only; no stream opened, no mic capture).
        #[cfg(windows)]
        {
            use windows::Win32::Media::Audio::{eConsole, eRender, DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator};
            use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
            let audio = (|| -> Result<String, String> {
                unsafe {
                    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| format!("unknown (audio endpoint enumeration unavailable: {e})"))?;
                    let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                        .map_err(|e| format!("unknown (audio output enumeration failed: {e})"))?;
                    let count = collection.GetCount()
                        .map_err(|e| format!("unknown (audio output count failed: {e})"))?;
                    let default = enumerator.GetDefaultAudioEndpoint(eRender, eConsole);
                    match (count, default) {
                        (0, _) => Err("unavailable (no active audio output endpoint)".into()),
                        (n, Ok(_)) => Ok(format!("OK ({n} active output endpoint(s); default endpoint present)")),
                        (n, Err(e)) => Ok(format!("warning ({n} active output endpoint(s); default endpoint unavailable: {e})")),
                    }
                }
            })();
            match audio {
                Ok(msg) => lines.push(format!("Audio output: {msg}")),
                Err(msg) if msg.starts_with("unavailable") => lines.push(format!("Audio output: FAIL - {msg}")),
                Err(msg) => lines.push(format!("Audio output: {msg}")),
            }
        }
        #[cfg(not(windows))]
        {
            lines.push("Audio output: unknown (non-Windows build)".into());
        }

        // Video backend: report compiled/runtime probe without creating a swapchain/window.
        #[cfg(windows)]
        {
            lines.push("Video backend: D3D11-capable Windows build expected; runtime adapter/D3D11 device not probed (non-invasive check does not create graphics device).".into());
        }
        #[cfg(not(windows))]
        {
            lines.push("Video backend: unknown (non-Windows build)".into());
        }

        // Listener/port requirements: cannot probe without reserving ports.
        // Read-only check of the OS listener table. Nothing is bound or listened on.
        match mode.listener {
            super::ReadinessListener::ManagedApRequiresStart => {
                lines.push("Listener: scoped AP address and port availability require live Start.".into());
            }
            super::ReadinessListener::ProbeLan => {
                lines.push(crate::listener_readiness::probe(&c.iface, crate::listener_readiness::AIRPLAY_LISTENER_PORT)
                    .report_line(crate::listener_readiness::AIRPLAY_LISTENER_PORT));
            }
        }
        lines.push(format!("State directory: {}", c.state));
        lines.push("No radio/network changes were made and no microphone was captured.".into());
        lines
    }

    fn prepare(c: Config, operation: Preflight) -> Result<Prepared, Box<dyn Error>> {
        use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_MULTITHREADED};
        struct Apartment;
        impl Drop for Apartment{fn drop(&mut self){unsafe{CoUninitialize();}}}
        unsafe{CoInitializeEx(None,COINIT_MULTITHREADED).ok()?;}
        let _apartment=Apartment;
        let mut args = c.args()?;
        if c.managed_hotspot {
            // Read-only inventory + selector validation; no publisher/radio start.
            crate::wifi_direct::preflight(&c.iface)?;
        } else {
            crate::lan::snapshot(&c.iface, &c.ssid)?;
        }
        let signer = crate::open_signer(&crate::Signer::LocalDir(PathBuf::from(&c.mfi)))
            .map_err(|_| "Cannot open local MFi credentials. Check the selected directory and read permissions.")?;
        if signer.read_certificate().map_err(|_| "Cannot read the local MFi certificate. Check the credential files.")?.is_empty() {
            return Err("The local MFi certificate is empty. Select a valid credential directory.".into());
        }
        let (manual, mut expected_peer, mut fallback) = match operation {
            Preflight::Start(password, expected) => (password, expected, None),
            Preflight::ResumeFallback(password, plan) => (password, None, Some(plan)),
            Preflight::Check => {
            let mut report = readiness_report(&c);
            if c.managed_hotspot {
                report.insert(3, "Interface selector: OK (validated read-only against enumerated virtual adapters; no radio activation).".into());
                if let Some(note) = super::mode_readiness(c.managed_hotspot).live_start_note {
                    report.insert(4, note.into());
                }
                return Ok(Prepared::Checked(report.join("\n")));
            }
            if let Some(ref profile_name) = c.phone_profile {
                if !c.choose_phone && !c.all_paired {
                    let paths = catplay_carplay_rx_gadget::WirelessIdentityPaths::new(c.state.as_str());
                    crate::lan::check_profile_ready(&paths, profile_name)?;
                    report.insert(3, format!("Paired phone profile: OK ({profile_name})"));
                    return Ok(Prepared::Checked(report.join("\n")));
                }
            }
            if !crate::lan::has_paired_phone_candidate(c.all_paired)
                .map_err(|_| "Cannot query paired devices. Check Bluetooth availability and Windows permissions.")?
            {
                return Err("No paired phone candidate. Pair the iPhone in Windows, then retry readiness.".into());
            }
            report.insert(3, "Paired phone candidate: OK (at least one candidate available)".into());
            return Ok(Prepared::Checked(report.join("\n")));
            }
        };
        if c.managed_hotspot {
            if !manual.is_empty() && !crate::wifi_direct::valid_wpa_passphrase(&manual) {
                return Err("Hotspot passphrase must contain 8-63 printable ASCII bytes".into());
            }
            return Ok(Prepared::Launch(c, Launch { args, password: manual, managed_hotspot: true, expected_peer: None, fallback: None }));
        }
        let paths=catplay_carplay_rx_gadget::WirelessIdentityPaths::new(c.state.as_str());
        if !c.choose_phone && !c.all_paired && c.phone_profile.is_none() && expected_peer.is_none() {
            let order=crate::phone_profiles::automatic_fallback_order(&paths,&crate::lan::PeerOptions::default())?;
            if let Some(plan)=fallback.as_mut() {
                if plan.stopped(true,&order).is_none() {
                    return Err("Automatic fallback cancelled: phone preferences changed or exhausted".into());
                }
            } else if order.len()>1 {
                let paired=crate::lan::paired_profile_addresses()?;
                if let Some(candidate)=order.iter().find(|p| paired.contains(&p.address)).cloned() {
                    fallback=crate::fallback::Plan::new(order,&candidate);
                }
            }
            if let Some(plan)=&fallback {
                // Keep the persisted setup in automatic mode. Pin only this
                // child launch to the current saved profile.
                let candidate=plan.current();
                if crate::phone_profiles::lookup_profile_peer_address_readonly(&paths,&candidate.name)?!=candidate.address {
                    return Err("Automatic fallback target identity changed".into());
                }
                crate::lan::check_profile_ready(&paths,&candidate.name)?;
                expected_peer=Some(candidate.address);
                args.extend(["--phone".into(), candidate.name.clone()]);
            }
        } else if fallback.is_some() {
            return Err("Automatic fallback cancelled by manual selection".into());
        }
        if fallback.is_none() {
            if let Some(expected)=expected_peer {
                let name=c.phone_profile.as_deref().ok_or("Switch target missing")?;
                if crate::phone_profiles::lookup_profile_peer_address_readonly(&paths,name)?!=expected {
                    return Err("Switch target identity changed".into());
                }
                crate::lan::check_profile_ready(&paths,name)?;
            }
        }
        let listener = crate::listener_readiness::probe(&c.iface, crate::listener_readiness::AIRPLAY_LISTENER_PORT);
        if listener.blocks_start() {
            return Err(listener.report_line(crate::listener_readiness::AIRPLAY_LISTENER_PORT).into());
        }
        let password = crate::wlan_profile::password(&c.iface, &c.ssid, manual)?;
        Ok(Prepared::Launch(c, Launch { args, password, managed_hotspot: false, expected_peer, fallback }))
    }
    fn detect(h: HWND) -> Result<(),Box<dyn Error>> {
        use windows::Networking::Connectivity::{NetworkInformation,NetworkConnectivityLevel};
        let mut connected=Vec::new();
        for p in NetworkInformation::GetConnectionProfiles()? {
            if !p.IsWlanConnectionProfile().unwrap_or(false) || p.GetNetworkConnectivityLevel()?==NetworkConnectivityLevel::None {continue;}
            let ssid=p.WlanConnectionProfileDetails()?.GetConnectedSsid()?.to_string();
            let id=format!("{:?}",p.NetworkAdapter()?.NetworkAdapterId()?);
            let plain=id.trim_matches(['{','}']);
            let mut candidates=vec![get(h,IFACE)?,id.clone(),format!("{{{}}}",plain.to_uppercase()),format!("{{{}}}",plain.to_lowercase()),plain.to_owned()];
            candidates.dedup();
            if let Some(iface)=candidates.into_iter().find(|i|super::super::lan::snapshot(i,&ssid).is_ok()) {
                connected.push((iface,ssid));
            }
        }
        if connected.len()!=1 {return Err("Could not identify exactly one usable connected WLAN. Enter its interface and SSID manually.".into());}
        if let Some((iface,ssid))=connected.pop() {set(h,IFACE,&iface);set(h,SSID,&ssid);}
        Ok(())
    }
    fn browse(h:HWND, field:i32)->Result<(),Box<dyn Error>> {
        use windows::Win32::{System::Com::{CoInitializeEx,CoUninitialize,CoCreateInstance,CoTaskMemFree,COINIT_APARTMENTTHREADED,CLSCTX_INPROC_SERVER},
            UI::Shell::{IFileOpenDialog,FileOpenDialog,FOS_PICKFOLDERS,FOS_FORCEFILESYSTEM,SIGDN_FILESYSPATH}};
        struct Apartment;
        impl Drop for Apartment {fn drop(&mut self){unsafe{CoUninitialize();}}}
        unsafe {
            CoInitializeEx(None,COINIT_APARTMENTTHREADED).ok()?;
            let _apartment=Apartment;
            let dialog:IFileOpenDialog=CoCreateInstance(&FileOpenDialog,None,CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()?|FOS_PICKFOLDERS|FOS_FORCEFILESYSTEM)?;
            if let Err(e)=dialog.Show(h) {
                if e.code().0==0x800704c7u32 as i32 {return Ok(());}
                return Err(e.into());
            }
            let path=dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let result=path.to_string();
            CoTaskMemFree(Some(path.0.cast()));
            set(h,field,&result?);
        }
        Ok(())
    }
    fn enable(h:HWND,id:i32,enabled:bool) {
        if let Ok(child)=unsafe{win::GetDlgItem(h,id)} {
            unsafe { let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(child, enabled); }
        }
    }
    fn controls(h:HWND,running:bool,stopping:bool) {
        let hotspot = checked(h,HOTSPOT);
        for id in [ADAPTER,IFACE,SSID,MFI,STATE,PASSWORD,HOTSPOT,MULTI,BROWSE_MFI,BROWSE_STATE,START,READINESS] {
            enable(h,id,!running);
        }
        for id in [PHONE_PROFILE,PICK_PROFILE,FORGET_PHONE,PHONE_PREFERENCES,CHOOSE,ALL,DETECT] {
            enable(h,id,!running&&!hotspot);
        }
        // Saved profiles can be explicitly switched while a LAN receiver
        // is running, but not during preflight or teardown.
        enable(h,PICK_PROFILE,!hotspot&&!stopping);
        set(h,PICK_PROFILE,if running { "Switch..." } else { "Saved..." });
        set(h,MODE_HELP,if hotspot { "Hotspot: use auto or a Wi-Fi Direct virtual adapter; stop Mobile Hotspot first." } else { "Existing LAN: use the same trusted Wi-Fi network." });
        set(h,PASSWORD_HELP,if hotspot { "Blank: reuse or generate a private hotspot passphrase." } else { "Leave password blank to use the saved Windows WLAN passphrase." });
        enable(h,MIC,!running&&cfg!(feature="desktop-mic"));
        enable(h,STOP,running&&!stopping);
        enable(h,RECONNECT,running&&!stopping);
    }
    fn stop(h:HWND,close:bool) {
        let running=CURRENT.with(|cell| {
            let mut cell=cell.borrow_mut();
            if let Some(d)=cell.as_mut() {
                // Cancelling preparation discards its result before any save or spawn.
                if d.preparing.is_some(){
                    if close {d.preparing.take();return false;}
                    d.cancel_prepare=true;
                    return true;
                }
                d.pending_switch.cancel();
                d.closing|=close;
                if let Some(r)=d.running.as_mut(){r.stop();return true;}
            }
            false
        });
        if running {
            controls(h,true,true);
            let preparing=CURRENT.with(|cell|cell.borrow().as_ref().is_some_and(|d|d.preparing.is_some()));
            set(h,STATUS,if preparing {"Cancelling validation..."}else{"Stopping receiver..."});
        }
        else if close {unsafe{let _=win::EndDialog(h,0);}}
        else {controls(h,false,false);set(h,STATUS,"Start cancelled.");}
    }
    fn start(h: HWND) {
        match get(h, PASSWORD) {
            Ok(password) => begin_preflight(h, Preflight::Start(password,None)),
            Err(e) => alert(h, &e.to_string()),
        }
    }

    fn begin_preflight(h: HWND, operation: Preflight) {
        let available=CURRENT.with(|cell|cell.borrow().as_ref().is_some_and(|d|d.running.is_none()&&d.preparing.is_none()&&!d.closing));
        if !available{return;}
        match collect(h) {
            Ok(config)=>begin_preflight_config(h,config,operation),
            Err(e)=>alert(h,&e.to_string()),
        }
    }
    fn begin_preflight_config(h:HWND, config:Config, operation:Preflight) {
        let available=CURRENT.with(|cell|cell.borrow().as_ref().is_some_and(|d|d.running.is_none()&&d.preparing.is_none()&&!d.closing));
        if !available{return;}
        let checking=matches!(operation,Preflight::Check);
        {
                let (tx,rx)=mpsc::sync_channel(1);
                match std::thread::Builder::new().name("catplay-setup-validation".into()).spawn(move||{
                    let _=tx.send(prepare(config,operation).map_err(|e|e.to_string()));
                }) {
                    Ok(_)=>{
                        if !checking { set(h,PASSWORD,""); }
                        CURRENT.with(|cell|if let Some(d)=cell.borrow_mut().as_mut(){d.preparing=Some(rx);d.cancel_prepare=false;});
                        controls(h,true,true);
                        enable(h,STOP,true);
                        receiver_status(h, if checking { "Checking network mode, signer and device readiness..." } else { "Validating network and credentials..." });
                    }
                    Err(e)=>alert(h,&format!("Cannot start validation: {e}")),
                }
        }
    }
    fn tick(h:HWND) {
        enum Action {None,Status(&'static str),Exited(bool,bool),Switch(String,String,u64),Fallback(crate::fallback::Plan,String),Failed,Abandoned(bool),Cancelled,Prepared(Result<Prepared,String>,PathBuf)}
        let action=CURRENT.with(|cell|{
            let mut cell=cell.borrow_mut();
            let Some(d)=cell.as_mut() else{return Action::None};
            if let Some(rx)=d.preparing.as_ref(){
                let result=match rx.try_recv(){
                    Ok(result)=>result,
                    Err(mpsc::TryRecvError::Empty)=>return Action::None,
                    Err(mpsc::TryRecvError::Disconnected)=>Err("Setup validation ended unexpectedly".into()),
                };
                d.preparing=None;
                if d.cancel_prepare {return Action::Cancelled;}
                return Action::Prepared(result,d.path.clone());
            }
            let Some(r)=d.running.as_mut() else{return Action::None};
            // Classify the poll first, then decide; failed polls request stop
            // immediately (EOF shutdown) and are bounded by ChildWatch.
            enum Outcome {Exited(bool,bool),Running(&'static str),Unconfirmed,Unrecoverable}
            let outcome=match r.child.try_wait() {
                Ok(Some(status))=>{
                    r.watch.tick(super::ChildPoll::Exited(status.success()),Instant::now());
                    Outcome::Exited(status.success(), status.code()==Some(control::FALLBACK_EXIT))
                },
                Ok(None)=>{
                    r.watch.tick(super::ChildPoll::Running,Instant::now());
                    Outcome::Running(if let Some(at)=r.stopping {
                        if at.elapsed()>Duration::from_secs(10) {
                            "Still stopping. Restart disabled until receiver exits."
                        }else{"Stopping receiver..."}
                    }else {
                        let evidence=r.advertisement.lock().ok().and_then(|s|s.current(Instant::now()));
                        r.phase.lock().map(|p|p.label_with_advertisement(evidence)).unwrap_or("Receiver running; status unavailable")
                    })
                },
                Err(_)=>{
                    d.pending_switch.cancel();
                    r.stop();
                    match r.watch.tick(super::ChildPoll::Unavailable,Instant::now()) {
                        super::ChildTick::Unrecoverable=>Outcome::Unrecoverable,
                        _=>Outcome::Unconfirmed,
                    }
                },
            };
            match outcome {
                Outcome::Exited(success, fallback_exit)=>{
                    let mut next=None;
                    if fallback_exit && !d.closing && r.stopping.is_none() && !NESTED_MODAL.with(|m| m.get()) {
                        if let Some(mut plan)=r.fallback.take() {
                            let peer=plan.current().clone();
                            if plan.request(&peer,crate::fallback::Attempt::PagingWindowElapsed,false) {
                                next=Some((plan,r.password.clone()));
                            }
                        }
                    }
                    d.running=None;
                    if let Some((plan,password))=next {
                        return Action::Fallback(plan,password);
                    }
                    if let Some((name,password,address))=d.pending_switch.exited(success,d.closing) {
                        Action::Switch(name,password,address)
                    } else { Action::Exited(success,d.closing) }
                },
                Outcome::Running(msg)=>Action::Status(msg),
                Outcome::Unconfirmed=>{if d.closing {d.running=None;Action::Abandoned(true)}else{Action::Failed}},
                Outcome::Unrecoverable=>{d.running=None;Action::Abandoned(d.closing)},
            }
        });
        let show=CURRENT.with(|cell|cell.borrow().as_ref().and_then(|d|d.running.as_ref()).is_some_and(|r|r.show_control.swap(false,Ordering::AcqRel)));
        if show {
            tray::show(h);
        }
        match action {
            Action::None=>{},
            Action::Cancelled=>{controls(h,false,false);receiver_status(h,"Setup check cancelled.");},
            Action::Status(msg)=>receiver_status(h, msg),
            Action::Prepared(Ok(Prepared::Checked(report)), _) => {
                controls(h, false, false);
                receiver_status(h, "Readiness checks completed (see details).");
                alert(h, &report);
            }
            Action::Prepared(result,path)=>{
                let (log_ring, log_dirty) = CURRENT.with(|cell| {
                    let cell = cell.borrow();
                    let d = cell.as_ref().unwrap();
                    (d.log_ring.clone(), d.log_dirty.clone())
                });
                let result=result.map_err(|e|->Box<dyn Error>{e.into()}).and_then(|prepared| {
                    let Prepared::Launch(config, launch) = prepared else { unreachable!() };
                    // Save only on the UI's accepted completion, never on a cancelled preflight.
                    config.save(&path)?;
                    if let Ok(mut ring)=log_ring.lock() { ring.clear(); }
                    log_dirty.store(true, Ordering::Release);
                    Ok((config, Running::spawn(launch, log_ring, log_dirty)?))
                });
                match result {
                    Ok((config, running))=>{
                        check(h,CHOOSE,false);check(h,ALL,false);
                        if config.phone_profile.is_none() {
                            set(h, PHONE_PROFILE, "");
                        }
                        CURRENT.with(|cell|if let Some(d)=cell.borrow_mut().as_mut(){
                            d.config = config;
                            d.running=Some(running);
                        });
                        controls(h,true,false);receiver_status(h,"Starting receiver...");
                    },
                    Err(e)=>{controls(h,false,false);receiver_status(h,"Setup check failed. Correct the setup and retry.");alert(h,&e.to_string());},
                }
            }
            Action::Fallback(plan,password)=>{
                let config=CURRENT.with(|cell|cell.borrow().as_ref().map(|d|d.config.clone()));
                if let Some(config)=config {
                    begin_preflight_config(h,config,Preflight::ResumeFallback(password,plan));
                }
            },
            Action::Switch(name,password,address)=>{
                let config=CURRENT.with(|cell|cell.borrow().as_ref().map(|d|d.config.clone()));
                let Some(mut config)=config else{return;};
                let paths=catplay_carplay_rx_gadget::WirelessIdentityPaths::new(config.state.as_str());
                // The saved name must still denote the same Classic address
                // after the previous child has fully exited.
                let valid=crate::phone_profiles::lookup_profile_peer_address_readonly(&paths,&name)
                    .is_ok_and(|current|current==address);
                if !valid {
                    controls(h,false,false);
                    receiver_status(h,"Switch cancelled: saved phone identity changed.");
                    return;
                }
                config.phone_profile=Some(name.clone());
                config.choose_phone=false;
                config.all_paired=false;
                set(h,PHONE_PROFILE,&name);
                check(h,CHOOSE,false);check(h,ALL,false);
                begin_preflight_config(h,config,Preflight::Start(password,Some(address)));
            },
            Action::Exited(success,close)=>{
                if close {unsafe{let _=win::EndDialog(h,0);}}
                else {
                    controls(h,false,false);
                    receiver_status(h, if success {"Stopped. Ready to start."}else{"Receiver exited with an error. Check diagnostic logs, then retry."});
                }
            },
            Action::Failed=>{
                controls(h,true,true);
                set(h,STATUS,"Cannot query receiver status; stop requested. Waiting for receiver exit...");
            },
            Action::Abandoned(close)=>{
                // Bounded recovery reached: the supervised child handle stopped
                // answering status polls and was asked to stop via pipe EOF.
                // Return the dialog to an idle state instead of staying
                // disabled forever; restarting stays a deliberate user action.
                controls(h,false,false);
                const MESSAGE:&'static str="Receiver exit could not be confirmed; a stop was requested. Verify no CatPlay receiver is still running (system tray or Task Manager) before starting again.";
                receiver_status(h,MESSAGE);
                if close {
                    alert(h,MESSAGE);
                    unsafe{let _=win::EndDialog(h,0);}
                }
            },
        }
    }
    fn receiver_status(h: HWND, status: &'static str) {
        let changed = CURRENT.with(|cell| cell.borrow_mut().as_mut().is_some_and(|dialog| {
            dialog.tray_status.replace(status) != Some(status)
        }));
        set(h, STATUS, status);
        if changed {
            tray::status(h, status);
        }
    }

    fn reconnect(h: HWND) {
        let result=CURRENT.with(|cell| cell.borrow_mut().as_mut().and_then(|d|d.running.as_mut()).map(|r|r.reconnect()));
        if let Some(Err(e))=result{alert(h,&format!("Reconnect request failed: {e}"));}
    }

    fn tray_command(h: HWND, command: u32) {
        use windows::core::w;
        if LOG_VIEWER.with(|cell| cell.borrow().is_some()) || NESTED_MODAL.with(|m| m.get()) {
            return;
        }
        if command == win::WM_LBUTTONUP || command == win::WM_LBUTTONDBLCLK {
            tray::show(h);
        } else if command == win::WM_RBUTTONUP {
            let actions = CURRENT.with(|cell| {
                cell.borrow().as_ref().map_or(ActionState::default(), |d| ActionState {
                    running: d.running.is_some(),
                    stopping: d.running.as_ref().is_some_and(|r| r.stopping.is_some()),
                    preparing: d.preparing.is_some(),
                    cancel_prepare: d.cancel_prepare,
                    closing: d.closing,
                })
            });
            match tray::menu(h, &[
                (SHOW, true, w!("Show receiver setup")),
                (START, actions.can_start(), w!("Start receiver")),
                (STOP, actions.can_stop(), w!("Stop receiver")),
                (RECONNECT, actions.can_reconnect(), w!("Reconnect receiver")),
                (CANCEL, true, w!("Quit CatPlay")),
            ]) {
                Ok(SHOW) => tray::show(h),
                Ok(START) => { tray::show(h); start(h); }
                Ok(STOP) => stop(h, false),
                Ok(RECONNECT) => { tray::show(h); reconnect(h); }
                Ok(CANCEL) => stop(h, true),
                _ => {}
            }
        }
    }

    fn install_tray(h: HWND) {
        let installed = tray::install(h);
        // Minimize works regardless of tray; the tray is an optional status/menu surface.
        enable(h, HIDE, true);
        if installed {
            let status = CURRENT.with(|cell| cell.borrow().as_ref().and_then(|d| d.tray_status));
            if let Some(status) = status { tray::status(h, status); }
        } else {
            tray::show(h);
        }
    }

    unsafe extern "system" fn proc(h: HWND,msg:u32,w:WPARAM,l:LPARAM)->isize {
        match msg {
            win::WM_INITDIALOG => {
                tray::set_window_icon(h);
                CURRENT.with(|cell| if let Some(d)=cell.borrow().as_ref() {
                    let c=&d.config;
                    for (id,value) in [(ADAPTER,&c.adapter),(IFACE,&c.iface),(SSID,&c.ssid),(MFI,&c.mfi),(STATE,&c.state)] {set(h,id,value);}
                    set(h, PHONE_PROFILE, c.phone_profile.as_deref().unwrap_or(""));
                    check(h,HOTSPOT,c.managed_hotspot);
                    check(h,MIC,c.microphone && cfg!(feature="desktop-mic"));
                    check(h,MULTI,c.multitouch);
                    if !cfg!(feature="desktop-mic") {set(h,MIC,"Microphone unavailable in this build");}
                });
                controls(h,false,false);
                install_tray(h);
                match tray::login_enabled() {
                    Ok(enabled) => check(h, LOGIN, enabled),
                    Err(_) => enable(h, LOGIN, false),
                }
                if unsafe{win::SetTimer(h,1,250,None)}==0 {
                    alert(h,"Could not create receiver status timer.");
                    unsafe{let _=win::EndDialog(h,0);}
                }
                1
            }
            msg if TASKBAR_CREATED.get().is_some_and(|&registered| registered != 0 && msg == registered) => {
                install_tray(h);
                1
            }
            tray::MESSAGE => { tray_command(h, l.0 as u32); 1 }
            win::WM_TIMER=>{tick(h);1}
            win::WM_COMMAND if w.0 >> 16 == 0 => match (w.0 & 0xffff) as i32 {
                HOTSPOT => {
                    let idle=CURRENT.with(|cell|cell.borrow().as_ref().is_some_and(|d| d.running.is_none()&&d.preparing.is_none()&&!d.closing));
                    if idle {
                        set(h,PASSWORD,"");
                        if checked(h,HOTSPOT) {
                            set(h,IFACE,"auto");
                            let current=get(h,SSID).unwrap_or_default();
                            match state_paths_from_field(h).and_then(|p| p.ssid_for_hotspot_selection(&current).map_err(|e| e.into())) {
                                Ok(Some(ssid)) => set(h,SSID,&ssid),
                                Ok(None) => {}
                                Err(e) => alert(h,&format!("Could not prepare the hotspot network name: {e}")),
                            }
                            check(h,CHOOSE,false); check(h,ALL,false);
                        } else {
                            set(h,IFACE,"WiFi");
                            set(h,SSID,"");
                        }
                        controls(h,false,false);
                    }
                    1
                }
                START => {start(h);1}
                READINESS => {begin_preflight(h, Preflight::Check);1}
                HIDE => { unsafe { let _ = win::ShowWindow(h, win::SW_MINIMIZE); } 1 }
                LOGIN => {
                    let enabled = checked(h, LOGIN);
                    if let Err(e) = tray::set_login_enabled(enabled) {
                        check(h, LOGIN, tray::login_enabled().unwrap_or(false));
                        alert(h, &format!("Could not update login startup: {e}"));
                    }
                    1
                }
                CANCEL => {stop(h,true);1}
                STOP => {stop(h,false);1}
                RECONNECT => {reconnect(h);1}
                LOGS => {
                    if CURRENT.with(|cell| cell.borrow().as_ref().is_none_or(|d| d.closing)) {
                        return 1;
                    }
                    let state = CURRENT.with(|cell| {
                        let dialog = cell.borrow();
                        dialog.as_ref().filter(|d| d.running.is_some()).map(|d| d.config.state.clone())
                    });
                    let result = state.map_or_else(|| get(h, STATE), Ok).and_then(|state| {
                        let root = PathBuf::from(state);
                        if !root.is_absolute() {
                            return Err("Receiver state directory must be absolute".into());
                        }
                        show_logs(h, root.join("logs"))
                    });
                    if let Err(e) = result { alert(h, &e.to_string()); }
                    1
                }
                DETECT => {if let Err(e)=detect(h){alert(h,&e.to_string());} 1}
                BROWSE_MFI|BROWSE_STATE => {
                    let field=if (w.0&0xffff) as i32==BROWSE_MFI {MFI} else {STATE};
                    if let Err(e)=browse(h,field){alert(h,&e.to_string());}
                    1
                }
                PHONE_PREFERENCES => {
                    let idle = CURRENT.with(|cell| cell.borrow().as_ref().is_some_and(|d|
                        d.running.is_none() && d.preparing.is_none() && !d.closing));
                    if !idle { return 1; }
                    let result = (|| -> Result<(), Box<dyn Error>> {
                        let paths = state_paths_from_field(h)?;
                        let modes = vec!["Off (manual / remembered phone)".into(),
                            "Automatic (first preference only)".into(),
                            "Automatic with ordered fallback".into()];
                        let Some(mode) = pick_from_list(h, "Phone preferences", "Select startup connection policy.",
                            "Next", "Select a policy.", &modes)? else { return Ok(()); };
                        let mut order = Vec::new();
                        if mode != 0 {
                            let paired = crate::lan::paired_profile_addresses()?;
                            let mut remaining = crate::phone_profiles::profile_picker_entries(&paths, &paired)?;
                            if remaining.is_empty() { return Err("Save a phone profile first".into()); }
                            while !remaining.is_empty() {
                                let mut labels: Vec<String> = remaining.iter().map(|(_, label)| label.clone()).collect();
                                if !order.is_empty() { labels.push("Finish priority list".into()); }
                                let prompt = format!("Select preference {} (highest first).", order.len() + 1);
                                let Some(idx) = pick_from_list(h, "Ordered phone preferences", &prompt,
                                    "Next", "Select a phone or finish.", &labels)? else { return Ok(()); };
                                if idx == remaining.len() { break; }
                                order.push(remaining.remove(idx).0);
                            }
                        }
                        crate::phone_profiles::set_connection_preferences(&paths, &order, mode != 0, mode == 2)?;
                        if mode != 0 {
                            set(h, PHONE_PROFILE, "");
                            check(h, CHOOSE, false);
                            check(h, ALL, false);
                        }
                        alert(h, "Phone preferences saved. Apply at the next start; the current session is unchanged.");
                        Ok(())
                    })();
                    if let Err(e) = result { alert(h, &e.to_string()); }
                    1
                }
                PICK_PROFILE => {
                    let mode = CURRENT.with(|cell| {
                        cell.borrow().as_ref().and_then(|d| {
                            if d.preparing.is_some() || d.closing || d.config.managed_hotspot && d.running.is_some() { return None; }
                            match d.running.as_ref() {
                                None => Some(false),
                                Some(r) if r.stopping.is_none() => Some(true),
                                _ => None,
                            }
                        })
                    });
                    let Some(switching)=mode else{return 1;};
                    let result = state_paths_from_field(h).and_then(|paths| {
                        let paired = crate::lan::paired_profile_addresses()?;
                        let entries = crate::phone_profiles::profile_picker_entries(&paths, &paired)?;
                        if entries.is_empty() { return Ok(None); }
                        let labels: Vec<String> = entries.iter().map(|(_, label)| label.clone()).collect();
                        let picked = pick_from_list(
                            h,
                            "CatPlay - Saved phone profiles",
                            if switching { "Switch to a saved phone? The current connection will disconnect first." } else { "Select a saved phone profile to launch with its per-phone preferences." },
                            if switching { "Switch" } else { "Select" },
                            "Select a saved phone profile before continuing.",
                            &labels,
                        )?;
                        Ok(Some(picked.map(|idx| entries[idx].0.clone())))
                    });
                    match result {
                        Ok(None) => alert(h, "No saved phone profiles found in this state directory."),
                        Ok(Some(None)) => {}
                        Ok(Some(Some(name))) => {
                            if switching {
                                let result=(|| -> Result<bool,Box<dyn Error>> {
                                    let paths=state_paths_from_field(h)?;
                                    let address=crate::phone_profiles::lookup_profile_peer_address_readonly(&paths,&name)?;
                                    crate::lan::check_profile_ready(&paths,&name)?;
                                    Ok(CURRENT.with(|cell|{
                                        let mut cell=cell.borrow_mut();
                                        let Some(d)=cell.as_mut() else{return false;};
                                        if d.closing || d.preparing.is_some() {return false;}
                                        let Some(r)=d.running.as_mut() else{return false;};
                                        if r.stopping.is_some() {return false;}
                                        d.pending_switch.queue((name,r.password.clone(),address));
                                        r.stop();
                                        true
                                    }))
                                })();
                                match result {
                                    Ok(true)=>{controls(h,true,true);receiver_status(h,"Switching phone: disconnecting current receiver...");},
                                    Ok(false)=>alert(h,"Receiver state changed; choose the phone again."),
                                    Err(e)=>alert(h,&e.to_string()),
                                }
                            } else {
                                set(h, PHONE_PROFILE, &name);
                                check(h, CHOOSE, false);
                                check(h, ALL, false);
                            }
                        }
                        Err(e) => alert(h, &e.to_string()),
                    }
                    1
                }
                FORGET_PHONE => {
                    let idle = CURRENT.with(|cell| {
                        cell.borrow().as_ref().is_some_and(|d| {
                            d.running.is_none() && d.preparing.is_none() && !d.closing
                        })
                    });
                    if !idle { return 1; }
                    let result = (|| -> Result<String, Box<dyn Error>> {
                        let paths = state_paths_from_field(h)?;
                        let field_name = get(h, PHONE_PROFILE)?;
                        let trimmed = field_name.trim();
                        if !trimmed.is_empty() {
                            let removed = crate::phone_profiles::forget_profile_by_name(&paths, trimmed)?;
                            Ok(format!("Forgot phone profile '{removed}'; pairing identity unchanged."))
                        } else if let Some(removed) = crate::phone_profiles::forget_active_profile(&paths)? {
                            Ok(format!("Forgot active phone profile '{removed}'; pairing identity unchanged."))
                        } else {
                            Ok("Remembered phone cleared; pairing identity unchanged.".into())
                        }
                    })();
                    match result {
                        Ok(msg) => {
                            set(h, PHONE_PROFILE, "");
                            alert(h, &msg);
                        }
                        Err(e) => alert(h, &e.to_string()),
                    }
                    1
                }
                _=>0,
            },
            win::WM_CLOSE => {stop(h,true);1}
            win::WM_DESTROY => {
                // The viewer is modeless but owned by setup's lifetime; close
                // it before the parent handle goes away.
                let viewer = LOG_WINDOW.with(|cell| cell.get());
                if !viewer.is_invalid() { unsafe { let _ = win::DestroyWindow(viewer); } }
                tray::remove(h);
                unsafe{let _=win::KillTimer(h,1);}
                1
            }
            _=>0,
        }
    }
    struct LogViewer {
        dir: PathBuf,
        ring: Arc<Mutex<crate::log_server::Ring>>,
        dirty: Arc<AtomicBool>,
        level: catplay_desktop::diagnostics::Level,
        component: String,
        filter: String,
        follow: bool,
        rows: Vec<u64>, // stable record IDs
        last_next_id: u64,
        last_base_id: u64,
    }

    thread_local! {
        static LOG_VIEWER: RefCell<Option<LogViewer>> = const { RefCell::new(None) };
        static LOG_WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
        static LOG_CLOSED: Cell<bool> = const { Cell::new(false) };
    }

    const LOG_LIST: i32 = 118;
    const LOG_SEARCH: i32 = 119;
    const LOG_FILTER: i32 = 120;
    const LOG_PAUSE: i32 = 121;
    const LOG_COPY: i32 = 122;
    const LOG_CLEAR: i32 = 123;
    const LOG_FOLDER_ID: i32 = 124;
    const LOG_EXPORT_ID: i32 = 125;
    const LOG_REFRESH_ID: i32 = 126;
    const LOG_COMPONENT: i32 = 127;
    const LOG_SEARCH_LABEL: i32 = 128;
    const LOG_COMPONENT_LABEL: i32 = 129;
    const PICKER_PROMPT: i32 = 130;

    fn log_template() -> Vec<u32> {
        let mut words = Vec::new();
        dword(&mut words, 0x90c808c4); // popup, caption, sysmenu, thickframe, modal frame, set font, center
        dword(&mut words, 0);
        words.extend([13, 0, 0, 560, 300, 0, 0]);
        words.extend(wide("CatPlay - Receiver logs"));
        words.push(9);
        words.extend(wide("Segoe UI"));
        control(&mut words, LOG_SEARCH_LABEL, STATIC, CHILD, [8, 8, 30, 10], "Search:");
        control(&mut words, LOG_SEARCH, EDIT_CLASS, EDIT, [40, 6, 104, 14], "");
        control(&mut words, LOG_FILTER, BUTTON_CLASS, BUTTON, [148, 6, 72, 14], "Level: Normal");
        control(&mut words, LOG_COMPONENT_LABEL, STATIC, CHILD, [216, 8, 52, 10], "Component:");
        control_named(&mut words, LOG_COMPONENT, "COMBOBOX",
            CHILD | TAB | 0x0002 /*CBS_DROPDOWN*/ | 0x0040 /*CBS_AUTOHSCROLL*/ | 0x00200000 /*WS_VSCROLL*/,
            [270, 6, 108, 120], "");
        control(&mut words, LOG_PAUSE, BUTTON_CLASS, BUTTON, [382, 6, 50, 14], "Pause");
        control(&mut words, LOG_REFRESH_ID, BUTTON_CLASS, BUTTON, [436, 6, 56, 14], "Refresh");
        control_named(&mut words, LOG_LIST, "SysListView32",
            CHILD | TAB | 0x0001 /*LVS_REPORT*/ | 0x1000 /*LVS_OWNERDATA*/ | 0x0008 /*LVS_SHOWSELALWAYS*/ | 0x00800000 /*WS_BORDER*/,
            [8, 26, 544, 244], "");
        control(&mut words, LOG_COPY, BUTTON_CLASS, BUTTON, [8, 278, 54, 14], "Copy");
        control(&mut words, LOG_CLEAR, BUTTON_CLASS, BUTTON, [66, 278, 74, 14], "Clear view");
        control(&mut words, LOG_FOLDER_ID, BUTTON_CLASS, BUTTON, [144, 278, 96, 14], "Open log folder");
        control(&mut words, LOG_EXPORT_ID, BUTTON_CLASS, BUTTON, [244, 278, 118, 14], "Export safe summary");
        control(&mut words, CANCEL, BUTTON_CLASS, BUTTON, [494, 278, 58, 14], "Close");
        if words.len() % 2 != 0 { words.push(0); }
        words.chunks_exact(2).map(|w| u32::from(w[0]) | (u32::from(w[1]) << 16)).collect()
    }

    fn log_list(h: HWND) -> HWND { unsafe { win::GetDlgItem(h, LOG_LIST).unwrap_or_default() } }

    fn lv_set_columns(list: HWND) {
        use windows::Win32::UI::Controls::{LVCOLUMNW, LVCF_TEXT, LVCF_WIDTH, LVCF_SUBITEM};
        let cols: [(&str, i32); 4] = [("Time", 90), ("Level", 60), ("Component", 110), ("Message", 420)];
        unsafe {
            for (i, (name, width)) in cols.iter().enumerate() {
                let mut text: Vec<u16> = wide(name);
                let col = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
                    cx: *width,
                    pszText: windows::core::PWSTR(text.as_mut_ptr()),
                    iSubItem: i as i32,
                    ..Default::default()
                };
                win::SendMessageW(list, 0x1000 + 97 /*LVM_INSERTCOLUMNW*/, WPARAM(i), LPARAM(&col as *const _ as isize));
            }
            let ex = 0x00000020 /*FULLROWSELECT*/ | 0x00000001 /*GRIDLINES*/ | 0x00010000 /*DOUBLEBUFFER*/;
            win::SendMessageW(list, 0x1000 + 54 /*LVM_SETEXTENDEDLISTVIEWSTYLE*/, WPARAM(0), LPARAM(ex as isize));
        }
    }

    fn rebuild_rows_from_snapshot(viewer: &mut LogViewer, snap: Vec<(u64, crate::log_server::Record)>, base: u64, next: u64) {
        viewer.last_base_id = base;
        viewer.last_next_id = next;
        viewer.rows.clear();
        for (id, r) in snap {
            if super::row_matches(&r, viewer.level, &viewer.component, &viewer.filter) { viewer.rows.push(id); }
        }
    }

    fn lv_set_count(list: HWND, count: usize) {
        unsafe { win::SendMessageW(list, 0x1000 + 47 /*LVM_SETITEMCOUNT*/, WPARAM(count), LPARAM(0)); }
    }

    fn lv_redraw_all(list: HWND) {
        let count = unsafe { win::SendMessageW(list, 0x1000 + 4 /*LVM_GETITEMCOUNT*/, WPARAM(0), LPARAM(0)).0 as isize };
        if count <= 0 { return; }
        unsafe { win::SendMessageW(list, 0x1000 + 21 /*LVM_REDRAWITEMS*/, WPARAM(0), LPARAM(count - 1)); }
    }

    fn lv_clear_selection(list: HWND) {
        // -1 (all items) with state mask LVIS_SELECTED=0x0002 cleared.
        unsafe {
            let state = windows::Win32::UI::Controls::LVITEMW { state: windows::Win32::UI::Controls::LIST_VIEW_ITEM_STATE_FLAGS(0), stateMask: windows::Win32::UI::Controls::LIST_VIEW_ITEM_STATE_FLAGS(0x0002), ..Default::default() };
            let _ = win::SendMessageW(list, 0x1000 + 43 /*LVM_SETITEMSTATE*/, WPARAM(usize::MAX), LPARAM(&state as *const _ as isize));
        }
    }

    fn refresh_component_combo(h: HWND) {
        let (options, selected) = LOG_VIEWER.with(|cell| {
            let st = cell.borrow();
            let Some(v) = st.as_ref() else { return (Vec::new(), String::new()); };
            let selected = v.component.clone();
            let mut options = match v.ring.lock() {
                Ok(ring) => super::component_options(ring.iter().map(|r| r.component.as_str())),
                Err(_) => Vec::new(),
            };
            // Keep a persisted filter visible even if its records were evicted;
            // otherwise the combo would show "all" while still filtering.
            if !selected.is_empty() && !options.iter().any(|name| *name == selected) {
                options.push(selected.clone());
                options.sort();
            }
            (options, selected)
        });
        let Ok(combo) = (unsafe { win::GetDlgItem(h, LOG_COMPONENT) }) else { return; };
        unsafe {
            win::SendMessageW(combo, 0x014B /*CB_RESETCONTENT*/, WPARAM(0), LPARAM(0));
            let all = wide("(all components)");
            win::SendMessageW(combo, 0x0143 /*CB_ADDSTRING*/, WPARAM(0), LPARAM(all.as_ptr() as isize));
            for name in &options {
                let text = wide(name);
                win::SendMessageW(combo, 0x0143 /*CB_ADDSTRING*/, WPARAM(0), LPARAM(text.as_ptr() as isize));
            }
            // The combo is editable: keep the edit field showing the active
            // filter (empty means all) instead of the list placeholder.
            win::SendMessageW(combo, 0x014E /*CB_SETCURSEL*/, WPARAM(usize::MAX), LPARAM(0));
            let current = wide(&selected);
            let _ = win::SetWindowTextW(combo, PCWSTR(current.as_ptr()));
        }
    }

    fn selected_component(h: HWND) -> String {
        // A list choice and typed text are the same filter field, so both
        // paths go through the editable combo's window text.
        super::normalize_component_filter(&get(h, LOG_COMPONENT).unwrap_or_default())
    }


    fn sync_log_view(h: HWND, rebuild: bool) {
        let list = log_list(h);
        // Compute new row state under RefCell+ring locks, but do not send
        // synchronous ListView messages while holding the RefCell borrow.
        let (follow, count, clear_sel) = LOG_VIEWER.with(|cell| {
            let mut st = cell.borrow_mut();
            let Some(v) = st.as_mut() else { return (false, 0usize, false); };
            let dirty = v.dirty.swap(false, Ordering::Acquire);
            if !(rebuild || dirty) {
                return (v.follow, v.rows.len(), false);
            }
            let ring = match v.ring.lock() { Ok(r) => r, Err(_) => return (v.follow, v.rows.len(), false) };
            let base = ring.base_id();
            let next = ring.next_id();
            let evicted = base != v.last_base_id;
            if rebuild || evicted || next < v.last_next_id {
                // Full rebuild on filter/level/rebuild request or ring eviction.
                // Eviction invalidates index->ID mapping; clear selection explicitly.
                let snap = ring.snapshot_entries();
                drop(ring);
                rebuild_rows_from_snapshot(v, snap, base, next);
                return (v.follow, v.rows.len(), true);
            }
            let prev_next = v.last_next_id;
            let snap = ring.snapshot_entries();
            v.last_base_id = base;
            v.last_next_id = next;
            drop(ring);
            for (id, r) in snap {
                if id >= prev_next {
                    if super::row_matches(&r, v.level, &v.component, &v.filter) { v.rows.push(id); }
                }
            }
            (v.follow, v.rows.len(), false)
        });

        if clear_sel { lv_clear_selection(list); }
        lv_set_count(list, count);
        // Owner-data rows are cached on screen; after a filter rebuild refresh
        // every visible row even when the filtered count is unchanged (for
        // example while typing in the search box).
        if clear_sel { lv_redraw_all(list); }
        unsafe { let _ = windows::Win32::Graphics::Gdi::InvalidateRect(list, None, true); }
        if follow {
            let count = unsafe { win::SendMessageW(list, 0x1000 + 4 /*LVM_GETITEMCOUNT*/, WPARAM(0), LPARAM(0)).0 as isize };
            if count > 0 {
                unsafe { let _ = win::SendMessageW(list, 0x1000 + 19 /*LVM_ENSUREVISIBLE*/, WPARAM((count - 1) as usize), LPARAM(1)); }
            }
        }
        let labels = LOG_VIEWER.with(|cell| cell.borrow().as_ref().map(|v| (
            format!("Level: {}", v.level.label()), if v.follow { "Pause" } else { "Resume" }
        )));
        if let Some((level, pause)) = labels {
            // Button widths are measured from their text, so a changed label
            // (filter level, Pause/Resume) must reflow the layout immediately.
            let level_changed = set_if_changed(h, LOG_FILTER, &level);
            let pause_changed = set_if_changed(h, LOG_PAUSE, &pause);
            if level_changed || pause_changed { layout_log_view(h); }
        }
    }

    fn lv_record_for_row(row: i32) -> Option<crate::log_server::Record> {
        LOG_VIEWER.with(|cell| {
            let st = cell.borrow();
            let v = st.as_ref()?;
            let &id = v.rows.get(row as usize)?;
            let ring = v.ring.lock().ok()?;
            ring.get_by_id(id).cloned()
        })
    }

    fn lv_text_for(item: i32, sub: i32) -> String {
        let Some(r) = lv_record_for_row(item) else { return String::new(); };
        match sub {
            0 => format_ts(r.ts_ms),
            1 => r.level.as_str().into(),
            2 => r.component,
            3 => r.message,
            _ => String::new(),
        }
    }

    fn format_ts(ts_ms: u128) -> String {
        let secs = ts_ms / 1000;
        let ms = ts_ms % 1000;
        format!("{secs}.{ms:03}")
    }

    fn copy_selected(list: HWND) {
        // Snapshot selected records under one lock to avoid mixed rows/fields.
        let rows = LOG_VIEWER.with(|cell| cell.borrow().as_ref().map(|v| v.rows.clone()).unwrap_or_default());
        let selected_ids: Vec<u64> = {
            let mut ids = Vec::new();
            let mut idx = -1i32;
            loop {
                idx = unsafe { win::SendMessageW(list, 0x1000 + 12 /*LVM_GETNEXTITEM*/, WPARAM(idx as usize), LPARAM(0x0002 /*LVNI_SELECTED*/ as isize)).0 as i32 };
                if idx < 0 { break; }
                if let Some(&id) = rows.get(idx as usize) { ids.push(id); }
            }
            ids
        };
        if selected_ids.is_empty() { return; }
        let lines: Vec<String> = LOG_VIEWER.with(|cell| {
            let st = cell.borrow();
            let Some(v) = st.as_ref() else { return Vec::new(); };
            let ring = match v.ring.lock() { Ok(r) => r, Err(_) => return Vec::new() };
            selected_ids.iter().filter_map(|id| {
                let r = ring.get_by_id(*id)?;
                Some([format_ts(r.ts_ms), r.level.as_str().into(), r.component.clone(), r.message.clone()].join("\t"))
            }).collect()
        });
        if lines.is_empty() { return; }
        set_clipboard_text(lines.join("\r\n"));
    }

    fn set_clipboard_text(text: String) {
        use windows::Win32::System::DataExchange::{OpenClipboard, CloseClipboard, EmptyClipboard, SetClipboardData};
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        use windows::Win32::Foundation::HANDLE;
        unsafe {
            if OpenClipboard(HWND::default()).is_err() { return; }
            let _ = EmptyClipboard();
            let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let bytes = wide.len() * 2;
            if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let ptr = GlobalLock(mem);
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
                    let _ = GlobalUnlock(mem);
                }
                let _ = SetClipboardData(13u32 /*CF_UNICODETEXT*/, HANDLE(mem.0));
            }
            let _ = CloseClipboard();
        }
    }

    /// Average character width of the system dialog font, in device pixels
    /// (the low word of GetDialogBaseUnits). Used only when no font or DC is available.
    fn dialog_base_char_width_px() -> i32 {
        unsafe { ((win::GetDialogBaseUnits() & 0xffff) as i32).max(1) }
    }

    /// Average character width for the window's message font, in device pixels.
    /// Derived from real font metrics (or dialog base units) so estimates scale
    /// with DPI and the user's text size instead of assuming a fixed 7 px/char.
    fn avg_char_width_px(hwnd: HWND) -> i32 {
        unsafe {
            use windows::Win32::Graphics::Gdi::{GetDC, GetTextMetricsW, ReleaseDC, SelectObject, TEXTMETRICW};
            let hdc = GetDC(hwnd);
            if hdc.0.is_null() { return dialog_base_char_width_px(); }
            let font = win::SendMessageW(hwnd, 0x0031 /*WM_GETFONT*/, WPARAM(0), LPARAM(0));
            let old = if font.0 != 0 {
                Some(SelectObject(hdc, windows::Win32::Graphics::Gdi::HGDIOBJ(font.0 as _)))
            } else { None };
            let mut metrics = TEXTMETRICW::default();
            let measured = GetTextMetricsW(hdc, &mut metrics).as_bool() && metrics.tmAveCharWidth > 0;
            if let Some(prev) = old { let _ = SelectObject(hdc, prev); }
            let _ = ReleaseDC(hwnd, hdc);
            if measured { metrics.tmAveCharWidth } else { dialog_base_char_width_px() }
        }
    }

    fn text_width_px(hwnd: HWND, text: &str) -> i32 {
        unsafe {
            use windows::Win32::Graphics::Gdi::{GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject};
            use windows::Win32::Foundation::SIZE;
            let hdc = GetDC(hwnd);
            if hdc.0.is_null() { return text.chars().count() as i32 * dialog_base_char_width_px(); }
            let font = win::SendMessageW(hwnd, 0x0031 /*WM_GETFONT*/, WPARAM(0), LPARAM(0));
            let old = if font.0 != 0 {
                Some(SelectObject(hdc, windows::Win32::Graphics::Gdi::HGDIOBJ(font.0 as _)))
            } else { None };
            let wide: Vec<u16> = text.encode_utf16().collect();
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(hdc, &wide, &mut size);
            if let Some(prev) = old { let _ = SelectObject(hdc, prev); }
            let _ = ReleaseDC(hwnd, hdc);
            size.cx.max(0)
        }
    }

    fn window_text(hwnd: HWND) -> String {
        let len = unsafe { win::GetWindowTextLengthW(hwnd) }.max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = unsafe { win::GetWindowTextW(hwnd, &mut buf) }.clamp(0, buf.len() as i32) as usize;
        String::from_utf16_lossy(&buf[..n])
    }

    fn control_text_width_px(parent: HWND, id: i32, fallback_chars: i32) -> i32 {
        match unsafe { win::GetDlgItem(parent, id) } {
            Ok(c) => {
                let text = window_text(c);
                if text.is_empty() { fallback_chars.max(0) * avg_char_width_px(c) }
                else { text_width_px(c, &text) }
            }
            // WM_GETMINMAXINFO can arrive before the controls exist; measure the
            // message font instead of assuming a fixed pixel width per character.
            Err(_) => fallback_chars.max(0) * avg_char_width_px(parent),
        }
    }

    /// True when every listed control exists. Minimum-size math must only use
    /// measured control text, so callers defer until this holds.
    fn controls_present(h: HWND, ids: &[i32]) -> bool {
        ids.iter().all(|&id| unsafe { win::GetDlgItem(h, id) }.is_ok())
    }

    /// Converts a client-area minimum into the window-rectangle minimum that
    /// WM_GETMINMAXINFO expects, so the caption and resize frame are included.
    fn window_min_size(h: HWND, client_w: i32, client_h: i32) -> (i32, i32) {
        unsafe {
            let style = win::GetWindowLongPtrW(h, win::GWL_STYLE) as u32;
            let ex_style = win::GetWindowLongPtrW(h, win::GWL_EXSTYLE) as u32;
            let mut rc = windows::Win32::Foundation::RECT { left: 0, top: 0, right: client_w, bottom: client_h };
            if win::AdjustWindowRectEx(&mut rc, win::WINDOW_STYLE(style), false, win::WINDOW_EX_STYLE(ex_style)).is_err() {
                return (client_w, client_h);
            }
            (rc.right - rc.left, rc.bottom - rc.top)
        }
    }

    /// Update a control's label and report whether it actually changed, so
    /// callers can reflow the layout only when the measured text changes.
    fn set_if_changed(h: HWND, id: i32, text: &str) -> bool {
        let Ok(c) = (unsafe { win::GetDlgItem(h, id) }) else { return false; };
        if window_text(c) == text { return false; }
        set(h, id, text);
        true
    }

    fn layout_log_view(h: HWND) {
        unsafe {
            let mut rc = windows::Win32::Foundation::RECT::default();
            if win::GetClientRect(h, &mut rc).is_err() { return; }
            let w = (rc.right - rc.left).max(0);
            let ht = (rc.bottom - rc.top).max(0);
            let margin = 8;
            let gap = 6;
            let top_h = 22;
            let bottom_h = 24;
            let btn_pad = 18; // horizontal padding inside a button (px)

            // Top row: [Search:] [edit] [Level btn] [Component:] [combo] [Pause] [Refresh]
            let search_label_w = (control_text_width_px(h, LOG_SEARCH_LABEL, 6) + 4).max(30);
            let filter_w = (control_text_width_px(h, LOG_FILTER, 11) + btn_pad).max(72);
            let component_label_w = (control_text_width_px(h, LOG_COMPONENT_LABEL, 9) + 4).max(52);
            let pause_w = (control_text_width_px(h, LOG_PAUSE, 5) + btn_pad).max(56);
            let refresh_w = (control_text_width_px(h, LOG_REFRESH_ID, 6) + btn_pad).max(56);
            let right_w = pause_w + gap + refresh_w;

            let mut x = margin;
            if let Ok(c) = win::GetDlgItem(h, LOG_SEARCH_LABEL) { let _ = win::MoveWindow(c, x, margin + 2, search_label_w, top_h - 4, true); }
            x += search_label_w + 2;
            let search_w = ((w - margin * 2) / 6).clamp(90, 180);
            if let Ok(c) = win::GetDlgItem(h, LOG_SEARCH) { let _ = win::MoveWindow(c, x, margin - 1, search_w, top_h, true); }
            x += search_w + gap;
            if let Ok(c) = win::GetDlgItem(h, LOG_FILTER) { let _ = win::MoveWindow(c, x, margin - 1, filter_w, top_h, true); }
            x += filter_w + gap;
            if let Ok(c) = win::GetDlgItem(h, LOG_COMPONENT_LABEL) { let _ = win::MoveWindow(c, x, margin + 2, component_label_w, top_h - 4, true); }
            x += component_label_w + 2;
            let combo_w = (w - margin - right_w - x - gap).max(70);
            if let Ok(c) = win::GetDlgItem(h, LOG_COMPONENT) { let _ = win::MoveWindow(c, x, margin - 1, combo_w, 140 /*dropdown list height*/, true); }
            let pause_x = w - margin - right_w;
            if let Ok(c) = win::GetDlgItem(h, LOG_PAUSE) { let _ = win::MoveWindow(c, pause_x, margin - 1, pause_w, top_h, true); }
            if let Ok(c) = win::GetDlgItem(h, LOG_REFRESH_ID) { let _ = win::MoveWindow(c, pause_x + pause_w + gap, margin - 1, refresh_w, top_h, true); }

            let list_top = margin + top_h + 8;
            // Bottom row: action buttons sized to text, Close right-aligned.
            // If buttons don't fit on one row, keep them on one row but shrink gap to 2 (better than clipping).
            let copy_w = (control_text_width_px(h, LOG_COPY, 4) + btn_pad).max(48);
            let clear_w = (control_text_width_px(h, LOG_CLEAR, 10) + btn_pad).max(70);
            let folder_w = (control_text_width_px(h, LOG_FOLDER_ID, 12) + btn_pad).max(90);
            let export_w = (control_text_width_px(h, LOG_EXPORT_ID, 17) + btn_pad).max(110);
            let close_w = (control_text_width_px(h, CANCEL, 5) + btn_pad).max(58);
            let buttons_total = copy_w + clear_w + folder_w + export_w + close_w + gap * 4;
            let use_gap = if buttons_total + margin * 2 <= w { gap } else { 2 };
            let list_h = (ht - list_top - bottom_h - margin - 6).max(40);
            let _ = win::MoveWindow(log_list(h), margin, list_top, (w - margin * 2).max(80), list_h, true);
            let y = list_top + list_h + 6;
            let mut bx = margin;
            for (id, bw) in [(LOG_COPY, copy_w), (LOG_CLEAR, clear_w), (LOG_FOLDER_ID, folder_w), (LOG_EXPORT_ID, export_w)] {
                if let Ok(c) = win::GetDlgItem(h, id) { let _ = win::MoveWindow(c, bx, y, bw, bottom_h, true); }
                bx += bw + use_gap;
            }
            let close_x = (w - margin - close_w).max(bx);
            if let Ok(c) = win::GetDlgItem(h, CANCEL) { let _ = win::MoveWindow(c, close_x, y, close_w, bottom_h, true); }

            use windows::Win32::UI::Controls::{LVCOLUMNW, LVCF_WIDTH};
            let fixed_cols = 90 + 60 + 110;
            let col_w = (w - margin * 2 - fixed_cols - 24).max(120);
            let col = LVCOLUMNW { mask: LVCF_WIDTH, cx: col_w, ..Default::default() };
            let _ = win::SendMessageW(log_list(h), 0x1000 + 96 /*LVM_SETCOLUMNW*/, WPARAM(3), LPARAM(&col as *const _ as isize));
        }
    }

    fn pause_follow(h: HWND) {
        LOG_VIEWER.with(|cell| if let Some(v)=cell.borrow_mut().as_mut() { v.follow = false; });
        if set_if_changed(h, LOG_PAUSE, "Resume") { layout_log_view(h); }
    }

    unsafe extern "system" fn log_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
        match msg {
            win::WM_INITDIALOG => {
                tray::set_window_icon(h);
                lv_set_columns(log_list(h));
                layout_log_view(h);
                refresh_component_combo(h);
                sync_log_view(h, true);
                unsafe { let _ = win::SetTimer(h, 2, 250, None); }
                return 1;
            }
            win::WM_GETMINMAXINFO => {
                // Controls are created after the window itself. Until they all
                // exist there is no measured text to size against, so keep the
                // system minimum and enforce the real one once they are present.
                if !controls_present(h, &[LOG_COPY, LOG_CLEAR, LOG_FOLDER_ID, LOG_EXPORT_ID, CANCEL, LOG_SEARCH_LABEL, LOG_FILTER, LOG_COMPONENT_LABEL, LOG_PAUSE, LOG_REFRESH_ID]) { return 0; }
                let mmi = unsafe { &mut *(l.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO) };
                // Compute minimum width from measured button text so scaled DPI / longer labels don't clip.
                let margin = 8;
                let gap = 6;
                let btn_pad = 18;
                let copy_w = (control_text_width_px(h, LOG_COPY, 4) + btn_pad).max(48);
                let clear_w = (control_text_width_px(h, LOG_CLEAR, 10) + btn_pad).max(70);
                let folder_w = (control_text_width_px(h, LOG_FOLDER_ID, 12) + btn_pad).max(90);
                let export_w = (control_text_width_px(h, LOG_EXPORT_ID, 17) + btn_pad).max(110);
                let close_w = (control_text_width_px(h, CANCEL, 5) + btn_pad).max(58);
                let bottom = margin + copy_w + gap + clear_w + gap + folder_w + gap + export_w + gap + close_w + margin;
                let search_label_w = (control_text_width_px(h, LOG_SEARCH_LABEL, 6) + 4).max(30);
                let filter_w = (control_text_width_px(h, LOG_FILTER, 11) + btn_pad).max(72);
                let component_label_w = (control_text_width_px(h, LOG_COMPONENT_LABEL, 9) + 4).max(52);
                let pause_w = (control_text_width_px(h, LOG_PAUSE, 5) + btn_pad).max(56);
                let refresh_w = (control_text_width_px(h, LOG_REFRESH_ID, 6) + btn_pad).max(56);
                let top = margin + search_label_w + 2 + 90 + gap + filter_w + gap + component_label_w + 2 + 70 + gap + pause_w + gap + refresh_w + margin;
                let (min_w, min_h) = window_min_size(h, bottom.max(top).max(520), 260);
                mmi.ptMinTrackSize.x = min_w;
                mmi.ptMinTrackSize.y = min_h;
                return 0;
            }
            win::WM_SIZE => { layout_log_view(h); return 0; }
            win::WM_TIMER => { if w.0 == 2 { sync_log_view(h, false); } return 1; }
            win::WM_NOTIFY => {
                if l.0 == 0 { return 0; }
                let nmhdr = unsafe { &*(l.0 as *const windows::Win32::UI::Controls::NMHDR) };
                if nmhdr.hwndFrom != log_list(h) { return 0; }
                if nmhdr.code == windows::Win32::UI::Controls::LVN_GETDISPINFOW {
                    let disp = unsafe { &mut *(l.0 as *mut windows::Win32::UI::Controls::NMLVDISPINFOW) };
                    let item = unsafe { &mut disp.item };
                    if (item.mask.0 & 0x0001 /*LVIF_TEXT*/) != 0 && item.cchTextMax > 0 && !item.pszText.0.is_null() {
                        let text = lv_text_for(item.iItem, item.iSubItem);
                        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                        let max = (item.cchTextMax as usize).saturating_sub(1);
                        let n = wide.len().saturating_sub(1).min(max);
                        unsafe {
                            std::ptr::copy_nonoverlapping(wide.as_ptr(), item.pszText.0, n);
                            *item.pszText.0.add(n) = 0;
                        }
                    }
                    return 0;
                }
                // Pause follow when the user inspects old rows via keyboard, selection, or scrollbar.
                if nmhdr.code == windows::Win32::UI::Controls::LVN_KEYDOWN {
                    pause_follow(h);
                    return 0;
                }
                if nmhdr.code == windows::Win32::UI::Controls::LVN_ITEMCHANGED {
                    let changed = unsafe { &*(l.0 as *const windows::Win32::UI::Controls::NMLISTVIEW) };
                    let state_changed = changed.uChanged.contains(windows::Win32::UI::Controls::LVIF_STATE);
                    let selected = (changed.uNewState & 0x0002 /*LVIS_SELECTED*/) != 0;
                    if state_changed && selected { pause_follow(h); }
                    return 0;
                }
                if nmhdr.code == windows::Win32::UI::Controls::LVN_BEGINSCROLL {
                    pause_follow(h);
                    return 0;
                }
                return 0;
            }
            win::WM_MOUSEWHEEL => {
                pause_follow(h);
                return 0;
            }
            win::WM_VSCROLL => {
                // ListView scrollbars notify the parent dialog.
                if unsafe { win::GetDlgItem(h, LOG_LIST).ok() }.is_some_and(|c| HWND(l.0 as *mut _) == c) {
                    pause_follow(h);
                }
                return 0;
            }
            win::WM_COMMAND => {
                let code = (w.0 >> 16) as u32;
                let id = (w.0 & 0xffff) as i32;
                // Edit notifications (EN_CHANGE, CBN_EDITCHANGE) refresh on
                // every keystroke, so typing never waits for blur or refocus.
                match (super::viewer_edit_action(code), id) {
                    (super::ViewerEdit::Search, LOG_SEARCH) => {
                        let filter = get(h, LOG_SEARCH).unwrap_or_default();
                        LOG_VIEWER.with(|cell| if let Some(v)=cell.borrow_mut().as_mut() { v.filter = filter; });
                        sync_log_view(h, true);
                        return 1;
                    }
                    (super::ViewerEdit::Component, LOG_COMPONENT) => {
                        let component = selected_component(h);
                        LOG_VIEWER.with(|cell| if let Some(v)=cell.borrow_mut().as_mut() { v.component = component; });
                        sync_log_view(h, true);
                        return 1;
                    }
                    _ => {}
                }
                match id {
                    LOG_FILTER => {
                        LOG_VIEWER.with(|cell| if let Some(v)=cell.borrow_mut().as_mut() { v.level = v.level.step(1); });
                        sync_log_view(h, true); return 1;
                    }
                    LOG_PAUSE => {
                        LOG_VIEWER.with(|cell| if let Some(v)=cell.borrow_mut().as_mut() { v.follow = !v.follow; });
                        sync_log_view(h, false); return 1;
                    }
                    LOG_COPY => { copy_selected(log_list(h)); return 1; }
                    LOG_CLEAR => {
                        LOG_VIEWER.with(|cell| {
                            if let Some(v)=cell.borrow_mut().as_mut() {
                                if let Ok(mut ring)=v.ring.lock() {
                                    ring.clear();
                                    v.last_base_id = ring.base_id();
                                    v.last_next_id = ring.next_id();
                                } else {
                                    v.last_base_id = 0;
                                    v.last_next_id = 0;
                                }
                                v.rows.clear();
                                v.dirty.store(false, Ordering::Release);
                            }
                        });
                        lv_clear_selection(log_list(h));
                        lv_set_count(log_list(h), 0); return 1;
                    }
                    LOG_REFRESH_ID => {
                        LOG_VIEWER.with(|cell| if let Some(v)=cell.borrow_mut().as_mut() { v.dirty.store(true, Ordering::Release); });
                        refresh_component_combo(h);
                        sync_log_view(h, true);
                        return 1;
                    }
                    LOG_FOLDER_ID => {
                        // ShellExecuteW can dispatch nested window messages. Never hold a
                        // RefCell borrow while entering the shell (or showing an alert).
                        let dir = LOG_VIEWER.with(|cell| cell.borrow().as_ref().map(|v| v.dir.clone()));
                        let result = (|| {
                            let dir = dir?;
                            if let Err(e)=crate::diagnostic_log::validate_log_directory(&dir) { return Some(format!("Receiver log folder unavailable: {e}")); }
                            let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
                            let verb = wide("open");
                            let r = unsafe { windows::Win32::UI::Shell::ShellExecuteW(h, PCWSTR(verb.as_ptr()), PCWSTR(path.as_ptr()), PCWSTR::null(), PCWSTR::null(), win::SW_SHOWNORMAL) };
                            if r.0 as isize <= 32 { return Some("Could not open the receiver log folder.".into()); }
                            None
                        })();
                        if let Some(message)=result { alert(h, &message); }
                        return 1;
                    }
                    LOG_EXPORT_ID => {
                        let result = LOG_VIEWER.with(|cell| {
                            let st = cell.borrow();
                            let Some(v)=st.as_ref() else { return Some("No receiver log entries are available to export.".into()); };
                            let ring = match v.ring.lock() { Ok(r) => r, Err(_) => return Some("No receiver log entries are available to export.".into()) };
                            if ring.is_empty() { return Some("No receiver log entries are available to export.".into()); }
                            // Single consistent snapshot under one lock.
                            let mut snapshot = String::new();
                            for r in ring.iter() {
                                snapshot.push_str(&format!("{} [{}] {}\n", r.ts_ms, r.stream.as_str(), r.message));
                            }
                            match crate::diagnostic_log::export_summary(&v.dir, &snapshot) {
                                Ok(path) => Some(format!("Saved a summary of event counts to {}", path.display())),
                                Err(e) => Some(format!("Could not save diagnostics summary: {e}")),
                            }
                        });
                        if let Some(message)=result { alert(h, &message); }
                        return 1;
                    }
                    CANCEL => { unsafe { let _ = win::DestroyWindow(h); } return 1; }
                    _ => {}
                }
            }
            win::WM_CLOSE => { unsafe { let _ = win::DestroyWindow(h); } return 1; }
            win::WM_DESTROY => {
                LOG_CLOSED.with(|closed| closed.set(true));
                unsafe { let _ = win::KillTimer(h, 2); }
                return 1;
            }
            _ => {}
        }
        0
    }

    fn ensure_common_controls() {
        use windows::Win32::UI::Controls::{InitCommonControlsEx, INITCOMMONCONTROLSEX, ICC_LISTVIEW_CLASSES};
        let icc = INITCOMMONCONTROLSEX { dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES };
        unsafe { let _ = InitCommonControlsEx(&icc); }
    }

    fn viewer_state_path() -> Option<PathBuf> {
        catplay_desktop::settings::default_config_dir().map(|dir| dir.join("windows-log-viewer.json"))
    }

    fn load_viewer_state() -> ViewerState {
        viewer_state_path()
            .and_then(|path| std::fs::read(path).ok())
            .map(|bytes| ViewerState::from_json(&bytes))
            .unwrap_or_default()
    }

    fn save_viewer_state(state: &ViewerState) {
        let Some(path) = viewer_state_path() else { return; };
        let bytes = state.to_json();
        if bytes.is_empty() { return; }
        // Best effort: viewer filters must never block closing the window.
        let _ = catplay_desktop::settings::atomic_save(&path, &bytes);
    }

    /// Open (or raise) the single modeless log-viewer window. The nested
    /// message loop keeps both this viewer and the setup dialog responsive,
    /// and `IsDialogMessageW` preserves keyboard navigation for whichever
    /// window owns focus.
    fn show_logs(parent: HWND, dir: PathBuf) -> Result<(), Box<dyn Error>> {
        if LOG_VIEWER.with(|cell| cell.borrow().is_some()) {
            let existing = LOG_WINDOW.with(|cell| cell.get());
            if !existing.is_invalid() {
                unsafe {
                    let _ = win::ShowWindow(existing, win::SW_RESTORE);
                    let _ = win::SetForegroundWindow(existing);
                }
            }
            return Ok(());
        }
        let (ring, dirty) = CURRENT.with(|cell| {
            let cell = cell.borrow();
            let d = cell.as_ref().ok_or("missing dialog state")?;
            Ok::<_, Box<dyn Error>>((d.log_ring.clone(), d.log_dirty.clone()))
        })?;
        if ring.lock().map(|r| r.is_empty()).unwrap_or(false) {
            if let Ok(text) = crate::diagnostic_log::recent_text(&dir) {
                if let Ok(mut r) = ring.lock() {
                    for line in text.lines() {
                        r.push(crate::log_server::parse_emitted_line(line, 0, crate::log_server::Stream::Stdout));
                    }
                }
                dirty.store(true, Ordering::Release);
            }
        }
        let state = load_viewer_state();
        LOG_VIEWER.with(|cell| *cell.borrow_mut() = Some(LogViewer {
            dir, ring, dirty,
            level: state.level,
            component: state.component,
            filter: String::new(), follow: true, rows: Vec::new(), last_next_id: 0, last_base_id: 0,
        }));
        ensure_common_controls();
        let template = log_template();
        let window = match unsafe { win::CreateDialogIndirectParamW(
            windows::Win32::Foundation::HINSTANCE::default(), template.as_ptr().cast(),
            parent, Some(log_proc), LPARAM(0),
        ) } {
            Ok(window) => window,
            Err(e) => {
                LOG_VIEWER.with(|cell| { cell.borrow_mut().take(); });
                return Err(e.into());
            }
        };
        LOG_WINDOW.with(|cell| cell.set(window));
        LOG_CLOSED.with(|cell| cell.set(false));
        let mut msg = win::MSG::default();
        let mut quit = false;
        loop {
            if LOG_CLOSED.with(|cell| cell.get()) { break; }
            let ret = unsafe { win::GetMessageW(&mut msg, HWND::default(), 0, 0) };
            if ret.0 <= 0 { quit = ret.0 == 0; break; }
            let handled = unsafe { win::IsDialogMessageW(window, &msg).as_bool() }
                || (unsafe { win::IsWindow(parent).as_bool() } && unsafe { win::IsDialogMessageW(parent, &msg).as_bool() });
            if !handled {
                unsafe { let _ = win::TranslateMessage(&msg); win::DispatchMessageW(&msg); }
            }
        }
        if quit { unsafe { win::PostQuitMessage(msg.wParam.0 as i32); } }
        LOG_WINDOW.with(|cell| cell.set(HWND::default()));
        let final_state = LOG_VIEWER.with(|cell| cell.borrow().as_ref().map(|v| ViewerState {
            level: v.level,
            component: v.component.clone(),
        }));
        if let Some(state) = final_state { save_viewer_state(&state); }
        LOG_VIEWER.with(|cell| { cell.borrow_mut().take(); });
        Ok(())
    }

    // The chooser only sees sanitized display names and returns an index.
    // The caller owns the enumerated identities and re-verifies the selected
    // peer before saving it. No device is preselected.
    struct ListPicker {
        names: Vec<String>,
        empty_hint: String,
    }
    thread_local! { static LIST_PICKER: RefCell<Option<ListPicker>> = const { RefCell::new(None) }; }
    fn layout_picker(h: HWND) {
        unsafe {
            let mut rc = windows::Win32::Foundation::RECT::default();
            if win::GetClientRect(h, &mut rc).is_err() { return; }
            let w = (rc.right - rc.left).max(0);
            let ht = (rc.bottom - rc.top).max(0);
            let margin = 10;
            let gap = 8;
            let btn_h = 22;
            let btn_pad = 18;
            let ok_w = (control_text_width_px(h, START, 7) + btn_pad).max(72);
            let cancel_w = (control_text_width_px(h, CANCEL, 6) + btn_pad).max(64);
            let prompt_h = 28;
            if let Ok(c) = win::GetDlgItem(h, PICKER_PROMPT) { let _ = win::MoveWindow(c, margin, 8, (w - margin * 2).max(80), prompt_h, true); }
            let list_top = 8 + prompt_h + 4;
            let list_h = (ht - list_top - btn_h - margin - 6).max(50);
            if let Ok(c) = win::GetDlgItem(h, PHONE_LIST) { let _ = win::MoveWindow(c, margin, list_top, (w - margin * 2).max(80), list_h, true); }
            let y = list_top + list_h + 6;
            let total = ok_w + gap + cancel_w;
            let mut x = (w - margin - total).max(margin);
            if let Ok(c) = win::GetDlgItem(h, START) { let _ = win::MoveWindow(c, x, y, ok_w, btn_h, true); }
            x += ok_w + gap;
            if let Ok(c) = win::GetDlgItem(h, CANCEL) { let _ = win::MoveWindow(c, x, y, cancel_w, btn_h, true); }
        }
    }

    unsafe extern "system" fn phone_proc(h: HWND,msg:u32,w:WPARAM,l:LPARAM)->isize {
        match msg {
            win::WM_INITDIALOG => {
                tray::set_window_icon(h);
                let populated=if let Ok(list)=unsafe{win::GetDlgItem(h,PHONE_LIST)} {
                    LIST_PICKER.with(|picker| picker.borrow().as_ref().is_some_and(|p| p.names.iter().enumerate().all(|(index,name)| {
                        let text=wide(&format!("{}. {}",index+1,name));
                        unsafe{win::SendMessageW(list,0x0180,WPARAM(0),LPARAM(text.as_ptr() as isize)).0==index as isize}
                    })))
                } else {false};
                if !populated || unsafe{win::SetTimer(h,2,250,None)}==0 {
                    alert(h,"Could not populate the selection list.");
                    unsafe{let _=win::EndDialog(h,0);}
                }
                layout_picker(h);
                1
            }
            win::WM_GETMINMAXINFO => {
                if !controls_present(h, &[START, CANCEL, PICKER_PROMPT]) { return 0; }
                let mmi = unsafe { &mut *(l.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO) };
                // Measure button/prompt text so high DPI or long localized labels don't clip.
                let margin = 10;
                let gap = 8;
                let btn_pad = 18;
                let ok_w = (control_text_width_px(h, START, 7) + btn_pad).max(72);
                let cancel_w = (control_text_width_px(h, CANCEL, 6) + btn_pad).max(64);
                let prompt_w = (control_text_width_px(h, PICKER_PROMPT, 24) + margin * 2).max(220);
                let buttons_w = margin + ok_w + gap + cancel_w + margin;
                let (min_w, min_h) = window_min_size(h, prompt_w.max(buttons_w).max(320), 220);
                mmi.ptMinTrackSize.x = min_w;
                mmi.ptMinTrackSize.y = min_h;
                return 0;
            }
            win::WM_SIZE => { layout_picker(h); return 0; }
            win::WM_TIMER=>{if catplay_desktop::bootstrap::shutdown_requested(){unsafe{let _=win::EndDialog(h,0);}}1}
            win::WM_DESTROY=>{unsafe{let _=win::KillTimer(h,2);}1}
            win::WM_COMMAND if w.0 >> 16 == 0 => match (w.0 & 0xffff) as i32 {
                START => {
                    if let Ok(list)=unsafe{win::GetDlgItem(h,PHONE_LIST)} {
                        let index=unsafe{win::SendMessageW(list,0x0188,WPARAM(0),LPARAM(0)).0};
                        if index>=0 {unsafe{let _=win::EndDialog(h,index+1);}}
                        else {
                            let hint = LIST_PICKER.with(|picker| picker.borrow().as_ref().map(|p| p.empty_hint.clone()).unwrap_or_else(|| "Select an item before continuing.".into()));
                            alert(h, &hint);
                        }
                    }
                    1
                },
                CANCEL => {unsafe{let _=win::EndDialog(h,0);} 1},
                _=>0,
            },
            win::WM_CLOSE => {unsafe{let _=win::EndDialog(h,0);} 1}
            _=>0,
        }
    }
    fn pick_from_list(
        parent: HWND,
        title: &str,
        prompt: &str,
        ok_label: &str,
        empty_hint: &str,
        names: &[String],
    ) -> Result<Option<usize>, Box<dyn Error>> {
        let _modal = ModalGuard::enter(parent != HWND::default());
        let mut v=Vec::new();
        dword(&mut v,0x80c808c0 | 0x00040000 /*WS_THICKFRAME*/);dword(&mut v,0);
        v.extend([4,0,0,280,160,0,0]);v.extend(wide(title));
        v.push(9);v.extend(wide("Segoe UI"));
        control(&mut v,PICKER_PROMPT,STATIC,CHILD,[10,8,260,22],prompt);
        control(&mut v,PHONE_LIST,0x83,CHILD|TAB|0x00800000|0x00200000|1,[10,32,260,99],"");
        // Initial positions; WM_SIZE/WM_INITDIALOG layout adjusts for actual text/DPI.
        control(&mut v,START,BUTTON_CLASS,BUTTON|1,[145,139,72,15],ok_label);
        control(&mut v,CANCEL,BUTTON_CLASS,BUTTON,[222,139,48,15],"Cancel");
        if v.len()%2!=0{v.push(0);}
        let t:Vec<u32>=v.chunks_exact(2).map(|w|u32::from(w[0])|(u32::from(w[1])<<16)).collect();
        LIST_PICKER.with(|picker| *picker.borrow_mut() = Some(ListPicker {
            names: names.to_vec(),
            empty_hint: empty_hint.to_owned(),
        }));
        let result=unsafe{win::DialogBoxIndirectParamW(windows::Win32::Foundation::HINSTANCE::default(),
            t.as_ptr().cast::<DLGTEMPLATE>(),parent,Some(phone_proc),LPARAM(0))};
        LIST_PICKER.with(|picker| { picker.borrow_mut().take(); });
        if result<0{return Err(std::io::Error::last_os_error().into());}
        if result==0{return Ok(None);}
        let index=(result-1) as usize;
        if index>=names.len(){return Err("Invalid selection".into());}
        Ok(Some(index))
    }
    pub(super) fn choose_phone(names:&[String])->Result<Option<usize>,Box<dyn Error>> {
        pick_from_list(
            HWND::default(),
            "CatPlay - Select paired iPhone",
            "Select the paired iPhone. Only this device receives the Wi-Fi configuration.",
            "Connect",
            "Select the iPhone explicitly before continuing.",
            names,
        )
    }
    pub(super) fn run()->Result<(),Box<dyn Error>> {
        let Some(_instance) = tray::Instance::acquire()? else { return Ok(()); };
        TASKBAR_CREATED.get_or_init(|| unsafe { win::RegisterWindowMessageW(windows::core::w!("TaskbarCreated")) });
        let path=catplay_desktop::settings::default_config_dir().ok_or("Cannot locate user config directory")?.join("windows-setup.json");
        let config=match Config::load(&path) {
            Ok(config)=>config,
            Err(e)=>{
                alert(HWND::default(),&format!("Could not load saved setup: {e}. The default values will be shown. Save and start replaces the saved setup."));
                Config::default()
            }
        };
        CURRENT.with(|cell| *cell.borrow_mut()=Some(Dialog{
            config,path,running:None,closing:false,preparing:None,cancel_prepare:false,pending_switch:PendingSwitch(None),tray_status:None,
            log_ring: Arc::new(Mutex::new(crate::log_server::Ring::new(crate::log_server::DEFAULT_CAPACITY))),
            log_dirty: Arc::new(AtomicBool::new(false)),
        }));
        let t=template();
        let result=unsafe {win::DialogBoxIndirectParamW(
            windows::Win32::Foundation::HINSTANCE::default(),
            t.as_ptr().cast::<DLGTEMPLATE>(),HWND::default(),Some(proc),LPARAM(0))};
        // Drop the pipe even on an unexpected dialog exit; the live process
        // requests shutdown on EOF. Normal Close waits for child termination.
        CURRENT.with(|cell|{cell.borrow_mut().take();});
        if result == -1 { return Err(std::io::Error::last_os_error().into()); }
        Ok(())
    }
}

#[cfg(windows)]
pub fn run() -> Result<(), Box<dyn Error>> { native::run() }

#[cfg(windows)]
pub fn choose_phone(names:&[String])->Result<Option<usize>,Box<dyn Error>> {native::choose_phone(names)}

#[cfg(test)]
mod tests {
    #[test]
    fn pending_switch_requires_confirmed_successful_exit_and_is_one_shot() {
        let mut pending=super::PendingSwitch(None);
        pending.queue("phone B");
        assert_eq!(pending.exited(true,false),Some("phone B"));
        assert_eq!(pending.exited(true,false),None);
        pending.queue("phone C");
        assert_eq!(pending.exited(false,false),None);
        pending.queue("phone D");
        assert_eq!(pending.exited(true,true),None);
        pending.queue("phone E");
        pending.cancel();
        assert_eq!(pending.exited(true,false),None);
    }
    use super::*;

    #[test]
    fn child_watch_requests_stop_then_recovers_after_bounded_window() {
        let mut watch=ChildWatch::default();
        let t0=Instant::now();
        // Early poll failures stay within the bounded wait (stop already requested).
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0),ChildTick::Unconfirmed);
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+Duration::from_secs(5)),ChildTick::Unconfirmed);
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+POLL_FAILURE_RECOVERY_WINDOW-Duration::from_millis(1)),ChildTick::Unconfirmed);
        // Past the window the dialog must recover instead of staying disabled.
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+POLL_FAILURE_RECOVERY_WINDOW),ChildTick::Unrecoverable);
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+POLL_FAILURE_RECOVERY_WINDOW*2),ChildTick::Unrecoverable);
    }

    #[test]
    fn child_watch_resets_when_status_polling_recovers() {
        let mut watch=ChildWatch::default();
        let t0=Instant::now();
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0),ChildTick::Unconfirmed);
        assert_eq!(watch.tick(ChildPoll::Running,t0+Duration::from_secs(9)),ChildTick::Running);
        // A later failure opens a fresh bounded window instead of recovering immediately.
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+Duration::from_secs(9)),ChildTick::Unconfirmed);
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+Duration::from_secs(9)+POLL_FAILURE_RECOVERY_WINDOW),ChildTick::Unrecoverable);
    }

    #[test]
    fn child_watch_child_exit_clears_poll_failure_state() {
        let mut watch=ChildWatch::default();
        let t0=Instant::now();
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0),ChildTick::Unconfirmed);
        assert_eq!(watch.tick(ChildPoll::Exited(false),t0+Duration::from_secs(1)),ChildTick::Exited(false));
        assert_eq!(watch.tick(ChildPoll::Exited(true),t0+Duration::from_secs(2)),ChildTick::Exited(true));
        assert_eq!(watch.tick(ChildPoll::Unavailable,t0+Duration::from_secs(3)),ChildTick::Unconfirmed);
    }

    #[test]
    fn tray_actions_mirror_dialog_button_enable_matrix() {
        let idle=ActionState::default();
        assert!(idle.can_start() && !idle.can_stop() && !idle.can_reconnect());
        // Live receiver: start disabled; stop and reconnect available.
        let running=ActionState{running:true,..Default::default()};
        assert!(!running.can_start() && running.can_stop() && running.can_reconnect());
        // Teardown in progress: nothing may be restarted or reconnected.
        let stopping=ActionState{running:true,stopping:true,..Default::default()};
        assert!(!stopping.can_start() && !stopping.can_stop() && !stopping.can_reconnect());
        // Preflight: stop cancels it, reconnect waits for the outcome.
        let preparing=ActionState{preparing:true,..Default::default()};
        assert!(!preparing.can_start() && preparing.can_stop() && !preparing.can_reconnect());
        let cancelling=ActionState{preparing:true,cancel_prepare:true,..Default::default()};
        assert!(!cancelling.can_stop());
        // A closing dialog exposes no restart or reconnect.
        let closing=ActionState{running:true,closing:true,..Default::default()};
        assert!(!closing.can_start() && !closing.can_reconnect());
    }

    #[test]
    fn fresh_setup_defaults_enable_supported_inputs() {
        let c=Config::default();
        // Microphone is on only where capture is compiled in; multitouch has
        // no build gate. Unsupported builds stay fail-closed.
        assert_eq!(c.microphone,cfg!(feature="desktop-mic"));
        #[cfg(feature="desktop-mic")]
        assert!(c.microphone);
        #[cfg(not(feature="desktop-mic"))]
        assert!(!c.microphone);
        assert!(c.multitouch);
        // No saved setup file means fresh defaults, not legacy false values.
        let missing=std::env::temp_dir().join(format!("catplay-setup-fresh-{}-missing.json",std::process::id()));
        let _=std::fs::remove_file(&missing);
        assert_eq!(Config::load(&missing).unwrap(),c);
    }

    #[test]
    fn explicit_disabled_inputs_roundtrip_and_enabled_values_stay_enabled() {
        let dir=std::env::temp_dir().join(format!("catplay-setup-inputs-{}",std::process::id()));
        let path=dir.join("setup.json");
        let mut c=Config::default();
        c.ssid="Fixture Wi-Fi".into();
        // An explicit saved false must never be turned back into the new default.
        c.microphone=false; c.multitouch=false;
        c.save(&path).unwrap();
        let loaded=Config::load(&path).unwrap();
        assert!(!loaded.microphone);
        assert!(!loaded.multitouch);
        // Existing enabled values remain enabled across save/load too.
        c.microphone=cfg!(feature="desktop-mic");
        c.multitouch=true;
        c.save(&path).unwrap();
        let loaded=Config::load(&path).unwrap();
        assert_eq!(loaded.microphone,c.microphone);
        assert!(loaded.multitouch);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn viewer_filter_state_roundtrips_without_touching_producer_preset() {
        let state=ViewerState{ level: catplay_desktop::diagnostics::Level::Diagnostic, component:"wifi_direct.error".into() };
        let bytes=state.to_json();
        let value: serde_json::Value=serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["version"].as_u64(),Some(1));
        assert_eq!(value["level"].as_str(),Some("Diagnostic"));
        assert_eq!(value["component"].as_str(),Some("wifi_direct.error"));
        // The viewer store must not carry the receiver producer logging preset.
        assert!(value.get("log_level").is_none());
        assert!(value.get("producer").is_none());
        assert_eq!(ViewerState::from_json(&bytes),state);
        // Corrupt, unknown-version or partial state falls back to Normal/all,
        // never to a producer preset.
        assert_eq!(ViewerState::from_json(br#"{"version":99,"level":"Trace"}"#),ViewerState::default());
        assert_eq!(ViewerState::from_json(b"not json"),ViewerState::default());
        assert_eq!(ViewerState::from_json(br#"{"version":1,"level":"bogus","component":null}"#),ViewerState::default());
    }

    #[test]
    fn viewer_filters_combine_level_component_and_search_independently() {
        let record=|line:&str| crate::log_server::parse_emitted_line(line,0,crate::log_server::Stream::Stdout);
        let normal=record("1 [stdout] lifecycle: ready");
        let diagnostic=record("2 [stdout] source: video");
        let trace=record("3 [stdout] video_input: packet");
        let wifi=record("4 [stderr] WIFI_DIRECT_ERROR stage=association");
        use catplay_desktop::diagnostics::Level as ViewerLevel;
        assert!(row_matches(&normal,ViewerLevel::Normal,"",""));
        assert!(!row_matches(&diagnostic,ViewerLevel::Normal,"",""));
        assert!(row_matches(&diagnostic,ViewerLevel::Diagnostic,"",""));
        assert!(!row_matches(&trace,ViewerLevel::Diagnostic,"",""));
        assert!(row_matches(&trace,ViewerLevel::Trace,"",""));
        // Component filter is prefix-based and independent from text search.
        assert!(row_matches(&wifi,ViewerLevel::Normal,"wifi_direct.error",""));
        assert!(!row_matches(&wifi,ViewerLevel::Normal,"wifi_direct.phase",""));
        assert!(row_matches(&wifi,ViewerLevel::Normal,"wifi_direct",""));
        assert!(row_matches(&wifi,ViewerLevel::Normal,"","association"));
        assert!(row_matches(&wifi,ViewerLevel::Normal,"","wifi_direct"));
        assert!(!row_matches(&wifi,ViewerLevel::Normal,"wifi_direct.error","no-match"));
    }

    #[test]
    fn viewer_edit_notifications_apply_on_every_keystroke_without_focus_change() {
        // Search and the editable component field must rebuild on each edit;
        // focus notifications must never be required to see fresh results.
        assert_eq!(viewer_edit_action(0x0300 /*EN_CHANGE*/),ViewerEdit::Search);
        assert_eq!(viewer_edit_action(0x0005 /*CBN_EDITCHANGE*/),ViewerEdit::Component);
        assert_eq!(viewer_edit_action(0x0001 /*CBN_SELCHANGE*/),ViewerEdit::Component);
        for focus in [0x0100 /*EN_SETFOCUS*/,0x0101 /*EN_KILLFOCUS*/,0x0200 /*EN_UPDATE*/,0 /*BN_CLICKED*/] {
            assert_eq!(viewer_edit_action(focus),ViewerEdit::Ignore,"{focus:#x}");
        }
    }

    #[test]
    fn viewer_component_filter_accepts_typed_prefixes_and_exact_names() {
        assert!(component_matches("wifi_direct.phase",""));
        assert!(component_matches("wifi_direct.phase","  wifi_direct  "));
        assert!(component_matches("wifi_direct.phase","wifi_direct.p"));
        assert!(component_matches("wifi_direct.ERROR","wifi_direct.error"));
        assert!(!component_matches("wifi_direct.phase","wifi_direct.error"));
        assert!(!component_matches("receiver","wifi_direct"));
        // The editable field's list placeholder is the no-filter choice.
        assert_eq!(normalize_component_filter("(all components)"),"");
        assert_eq!(normalize_component_filter("  receiver "),"receiver");
        // Structured Wi-Fi supervision lines reach stable, filterable categories.
        for (line,component) in [
            ("WIFI_DIRECT_PHASE=starting","wifi_direct.phase"),
            ("WIFI_DIRECT_PEER=endpoint_correlated","wifi_direct.peer"),
            ("WIFI_DIRECT_ERROR stage=association","wifi_direct.error"),
        ] {
            let record=crate::log_server::parse_emitted_line(line,0,crate::log_server::Stream::Stderr);
            assert_eq!(record.component,component,"{line}");
            assert!(row_matches(&record,catplay_desktop::diagnostics::Level::Normal,component,""),"{line}");
            assert!(!row_matches(&record,catplay_desktop::diagnostics::Level::Normal,"wifi_direct.cleanup",""),"{line}");
        }
    }

    #[test]
    fn viewer_component_options_are_sorted_unique_observed_names() {
        let names=component_options(["receiver","wifi_direct.phase","receiver","(text)"].into_iter());
        assert_eq!(names,vec!["(text)".to_string(),"receiver".to_string(),"wifi_direct.phase".to_string()]);
        assert!(component_options(std::iter::empty::<&str>()).is_empty());
    }

    #[test]
    fn config_roundtrip_excludes_one_shot_choices_and_secrets() {
        let dir=std::env::temp_dir().join(format!("catplay-setup-{}",std::process::id()));
        let path=dir.join("setup.json");
        let mut c=Config::default(); c.ssid="Fixture Wi-Fi".into(); c.choose_phone=true;
        c.save(&path).unwrap();
        let text=std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("password")); assert!(!text.contains("choose_phone")); assert!(!text.contains("all_paired"));
        c.choose_phone=false; assert_eq!(Config::load(&path).unwrap(),c);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn config_builds_existing_lan_args_without_secrets() {
        let mut c=Config::default();
        c.ssid="Test network".into();
        let root=std::env::temp_dir(); c.state=root.join("state").to_string_lossy().into_owned();
        c.mfi=root.join("mfi folder").to_string_lossy().into_owned();
        c.multitouch=true; c.choose_phone=true;
        let args=c.args().unwrap();
        assert!(args.iter().any(|a|a=="--existing-lan"));
        assert!(args.iter().any(|a|a=="--multitouch"));
        assert!(args.iter().any(|a|a=="--choose-phone"));
        assert!(args.iter().any(|a|a=="--gui-phone-picker"));
        assert!(!args.iter().any(|a|a=="--phone"));
        c.choose_phone=false;
        c.phone_profile=Some("Work iPhone".into());
        let profile_args=c.args().unwrap();
        assert!(profile_args.windows(2).any(|w|w==["--phone","Work iPhone"]));
        c.phone_profile=Some("--invalid".into());
        assert!(c.args().is_err());
        c.phone_profile=None;
        c.ssid="".into(); assert!(c.args().is_err());
    }
    #[test]
    fn managed_hotspot_args_are_exclusive_and_settings_persist() {
        let mut c=Config::default();
        c.managed_hotspot=true;
        c.iface="auto".into();
        c.ssid="CatPlay".into();
        let root=std::env::temp_dir().join(format!("catplay-setup-hotspot-{}",std::process::id()));
        c.state=root.join("state").to_string_lossy().into_owned();
        c.mfi=root.join("mfi").to_string_lossy().into_owned();
        c.phone_profile=Some("Work iPhone".into());
        c.choose_phone=true;
        c.all_paired=true;
        let args=c.args().unwrap();
        assert_eq!(&args[..4], &["--live","default","auto","CatPlay"]);
        assert!(args.iter().any(|a|a=="--wifi-direct"));
        for excluded in ["--existing-lan","--phone","--choose-phone","--all-paired-peers","--gui-phone-picker"] {
            assert!(!args.iter().any(|a|a==excluded));
        }
        let path=root.join("setup.json");
        c.save(&path).unwrap();
        c.choose_phone=false; c.all_paired=false;
        assert_eq!(Config::load(&path).unwrap(),c);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn launch_password_env_keeps_mode_credentials_separate() {
        // Managed hotspot: a typed passphrase goes only to the lab variable.
        assert_eq!(launch_password_env(true, "hotspot-secret"),
            vec![("CATPLAY_LAB_WIFI_PASSWORD", "hotspot-secret".to_string())]);
        // Blank managed passphrase sets nothing: the child generates or
        // reuses the passphrase in private receiver state.
        assert!(launch_password_env(true, "").is_empty());
        // Existing LAN: the passphrase goes only to the LAN variable, even
        // though prepare() guarantees a validated non-empty value by spawn.
        assert_eq!(launch_password_env(false, "lan-secret"),
            vec![("CATPLAY_LAN_WIFI_PASSWORD", "lan-secret".to_string())]);
        assert_eq!(launch_password_env(false, ""),
            vec![("CATPLAY_LAN_WIFI_PASSWORD", String::new())]);
        // Neither mode ever carries the other mode's variable or value.
        for (managed, password) in [(true, "hotspot-secret"), (false, "lan-secret")] {
            for (key, value) in launch_password_env(managed, password) {
                assert_eq!(key == "CATPLAY_LAB_WIFI_PASSWORD", managed);
                assert!(!value.is_empty());
            }
        }
    }
    #[test]
    fn mode_readiness_is_noninvasive_and_mode_specific() {
        // Existing LAN keeps its LAN readiness summary and read-only listener probe.
        let lan = mode_readiness(false);
        assert!(lan.summary.starts_with("WLAN: OK"));
        assert_eq!(lan.live_start_note, None);
        assert_eq!(lan.listener, ReadinessListener::ProbeLan);

        // Managed hotspot neither probes the LAN listener nor starts the AP:
        // the live-start note is explicit and no radio action is attempted.
        let hotspot = mode_readiness(true);
        assert!(hotspot.summary.starts_with("Hotspot: no active Wi-Fi Direct GO"));
        assert!(hotspot.summary.contains("requires Start"));
        let note = hotspot.live_start_note.expect("hotspot readiness note");
        assert!(note.contains("no radio activation attempted"));
        assert_eq!(hotspot.listener, ReadinessListener::ManagedApRequiresStart);
    }

    #[test]
    fn fresh_and_legacy_setup_default_to_existing_lan() {
        // No saved mode means the current LAN default is retained.
        assert!(!Config::default().managed_hotspot);
        let dir=std::env::temp_dir().join(format!("catplay-setup-lan-default-{}",std::process::id()));
        let mut expected=Config::default();
        expected.ssid="Home WLAN".into(); expected.microphone=false; expected.multitouch=false;
        let legacy=serde_json::to_vec_pretty(&serde_json::json!({
            "version":1,"adapter":expected.adapter,"iface":expected.iface,"ssid":expected.ssid,
            "mfi":expected.mfi,"state":expected.state,"microphone":false,"multitouch":false
        })).unwrap();
        let legacy_path=dir.join("legacy.json");
        catplay_desktop::settings::atomic_save(&legacy_path,&legacy).unwrap();
        assert_eq!(Config::load(&legacy_path).unwrap(),expected);
        // A non-boolean mode is corrupt setup, not a silent default.
        let corrupt=serde_json::to_vec_pretty(&serde_json::json!({
            "version":1,"managed_hotspot":"yes","adapter":expected.adapter,"iface":expected.iface,
            "ssid":expected.ssid,"mfi":expected.mfi,"state":expected.state,
            "microphone":false,"multitouch":false
        })).unwrap();
        let corrupt_path=dir.join("corrupt.json");
        catplay_desktop::settings::atomic_save(&corrupt_path,&corrupt).unwrap();
        assert!(Config::load(&corrupt_path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn config_loads_legacy_setup_without_phone_profile_and_roundtrips_profile() {
        let dir=std::env::temp_dir().join(format!("catplay-setup-profile-{}",std::process::id()));
        let legacy_path=dir.join("legacy-setup.json");
        let mut expected=Config::default();
        expected.ssid="Home WLAN".into();
        // Legacy file explicitly persisted both inputs as disabled.
        expected.microphone=false;
        expected.multitouch=false;
        let legacy_json=serde_json::to_vec_pretty(&serde_json::json!({
            "version":1,"adapter":expected.adapter,"iface":expected.iface,"ssid":expected.ssid,
            "mfi":expected.mfi,"state":expected.state,"microphone":false,"multitouch":false
        })).unwrap();
        catplay_desktop::settings::atomic_save(&legacy_path,&legacy_json).unwrap();
        assert_eq!(Config::load(&legacy_path).unwrap(),expected);

        let profile_path=dir.join("profile-setup.json");
        expected.phone_profile=Some("Work iPhone".into());
        expected.save(&profile_path).unwrap();
        assert_eq!(Config::load(&profile_path).unwrap(),expected);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
