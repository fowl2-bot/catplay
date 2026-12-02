//! WinRT `WiFiDirectAdvertisementPublisher` legacy AP lifecycle.
//!
//! This module reuses the feasibility probe surface and adds the actual
//! lifecycle contract: start/stop/state transitions, status/error callbacks,
//! explicit adapter identification, cleanup, and best-effort observed channel
//! reporting where supported.
//!
//! No live radio activation is performed by tests. The Windows implementation is
//! behind `cfg(windows)`; synthetic tests exercise the state machine and
//! reporting contract on any platform.

use std::fmt;
use std::sync::{Arc, Mutex};

/// Configuration for a legacy Wi-Fi Direct autonomous GO advertisement.
///
/// Channel pinning is intentionally not supported by the public WinRT API; the
/// observed channel is reported after start when the platform exposes it.
#[derive(Clone, PartialEq, Eq)]
pub struct LegacyApConfig {
    /// Optional explicit Wi-Fi adapter ID. When `None`, the default adapter is
    /// resolved at start time and recorded in lifecycle events.
    pub adapter_id: Option<String>,
    /// SSID to advertise in legacy mode. If empty, Windows assigns a random
    /// `DIRECT-*` SSID; the effective SSID should be read back after start.
    pub ssid: Option<String>,
    /// Passphrase for legacy mode. If empty, Windows assigns a random passphrase.
    /// Callers must not log passphrases.
    pub passphrase: Option<String>,
    /// Autonomous group owner must be enabled for legacy GO behavior.
    pub autonomous_group_owner: bool,
}

impl Default for LegacyApConfig {
    fn default() -> Self {
        Self {
            adapter_id: None,
            ssid: None,
            passphrase: None,
            autonomous_group_owner: true,
        }
    }
}

impl fmt::Debug for LegacyApConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LegacyApConfig")
            .field("adapter_id", &self.adapter_id)
            .field("ssid", &self.ssid)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("autonomous_group_owner", &self.autonomous_group_owner)
            .finish()
    }
}

/// Lifecycle state as observed from the publisher and local transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleState {
    /// Publisher created/configured but not started.
    Idle,
    /// Start requested; waiting for StatusChanged.
    Starting,
    /// Publisher reports Started.
    Started,
    /// Stop requested; waiting for StatusChanged/cleanup.
    Stopping,
    /// Publisher reports Stopped after a start or explicit stop.
    Stopped,
    /// Publisher reports Aborted or a local error occurred.
    Failed,
}

impl LifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Started => "started",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for LifecycleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized publisher status from WinRT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublisherStatus {
    Created,
    Started,
    Stopped,
    Aborted,
    Unknown(i32),
}

impl PublisherStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Started => "Started",
            Self::Stopped => "Stopped",
            Self::Aborted => "Aborted",
            Self::Unknown(_) => "Unknown",
        }
    }

    pub fn from_i32(value: i32) -> Self {
        match value {
            0 => Self::Created,
            1 => Self::Started,
            2 => Self::Stopped,
            3 => Self::Aborted,
            other => Self::Unknown(other),
        }
    }
}

impl fmt::Display for PublisherStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(v) => write!(f, "Unknown({v})"),
            _ => f.write_str(self.as_str()),
        }
    }
}

/// Adapter identity used/selected for the lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AdapterIdentity {
    /// Platform adapter identifier (Windows Wi-Fi adapter/device ID where available).
    pub id: Option<String>,
    /// Human-readable description.
    pub description: Option<String>,
    /// Whether the adapter was explicitly requested by config.
    pub explicit: bool,
    /// Whether the adapter can support Wi-Fi Direct (best-effort observation).
    pub wifi_direct_supported: Option<bool>,
}

/// Observed channel information. Channel pinning is not requested or required.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObservedChannel {
    /// Channel number, if observed.
    pub channel: Option<u32>,
    /// Frequency in MHz, if observed.
    pub frequency_mhz: Option<u32>,
    /// Band label such as "2.4GHz"/"5GHz", if observed.
    pub band: Option<String>,
    /// How the channel was observed.
    pub source: Option<String>,
    /// Observation error/details when not supported.
    pub note: Option<String>,
    /// True only when observation is correlated to the actual Wi-Fi Direct AP interface.
    pub correlated: bool,
}

impl ObservedChannel {
    pub fn is_observed(&self) -> bool {
        self.correlated && (self.channel.is_some() || self.frequency_mhz.is_some())
    }

    pub fn is_uncorrelated_candidate(&self) -> bool {
        !self.correlated && self.channel.is_some()
    }
}

/// Lifecycle error category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleErrorKind {
    InvalidConfig,
    AdapterUnavailable,
    AdapterNotExplicitlyIdentified,
    Unsupported,
    WinRt,
    AlreadyStarted,
    NotStarted,
    Cleanup,
    StopUncertain,
}

impl LifecycleErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "invalid_config",
            Self::AdapterUnavailable => "adapter_unavailable",
            Self::AdapterNotExplicitlyIdentified => "adapter_not_explicitly_identified",
            Self::Unsupported => "unsupported",
            Self::WinRt => "winrt",
            Self::AlreadyStarted => "already_started",
            Self::NotStarted => "not_started",
            Self::Cleanup => "cleanup",
            Self::StopUncertain => "stop_uncertain",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleError {
    pub kind: LifecycleErrorKind,
    pub stage: &'static str,
    pub message: String,
    pub hresult: Option<u32>,
}

impl LifecycleError {
    pub fn new(kind: LifecycleErrorKind, stage: &'static str, message: impl Into<String>) -> Self {
        Self { kind, stage, message: message.into(), hresult: None }
    }

    pub fn with_hresult(mut self, hresult: u32) -> Self {
        self.hresult = Some(hresult);
        self
    }
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}: {}", self.kind.as_str(), self.stage, self.message)?;
        if let Some(hr) = self.hresult {
            write!(f, " (HRESULT 0x{hr:08X})")?;
        }
        Ok(())
    }
}

impl std::error::Error for LifecycleError {}

/// Event emitted by the lifecycle. Callbacks must not perform live radio actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEvent {
    pub generation: u64,
    pub state: LifecycleState,
    pub status: Option<PublisherStatus>,
    pub adapter: AdapterIdentity,
    pub observed_channel: ObservedChannel,
    pub effective_ssid: Option<String>,
    pub ap_interface_ready: bool,
    pub ap_readiness_note: Option<String>,
    pub error: Option<LifecycleError>,
    pub detail: Option<String>,
}

/// Callback invoked on state/status transitions.
pub type LifecycleCallback = Arc<dyn Fn(LifecycleEvent) + Send + Sync + 'static>;

/// A snapshot suitable for status/reporting surfaces.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct LifecycleSnapshot {
    pub generation: u64,
    pub state: LifecycleState,
    pub status: Option<PublisherStatus>,
    pub adapter: AdapterIdentity,
    pub observed_channel: ObservedChannel,
    pub effective_ssid: Option<String>,
    effective_passphrase: Option<String>,
    pub last_error: Option<LifecycleError>,
    pub started: bool,
    /// Fail-closed: true only when the actual AP interface has been explicitly correlated.
    pub ap_interface_ready: bool,
    pub ap_readiness_note: Option<String>,
}

impl fmt::Debug for LifecycleSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LifecycleSnapshot")
            .field("generation", &self.generation)
            .field("state", &self.state)
            .field("status", &self.status)
            .field("adapter", &self.adapter)
            .field("observed_channel", &self.observed_channel)
            .field("effective_ssid", &self.effective_ssid)
            .field(
                "effective_passphrase",
                &self.effective_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("last_error", &self.last_error)
            .field("started", &self.started)
            .field("ap_interface_ready", &self.ap_interface_ready)
            .field("ap_readiness_note", &self.ap_readiness_note)
            .finish()
    }
}

impl LifecycleSnapshot {
    /// Effective passphrase for iAP2/Wi-Fi Direct integration. Not exposed via Debug.
    pub fn effective_passphrase(&self) -> Option<&str> {
        self.effective_passphrase.as_deref()
    }
}

/// Only actual publisher terminal statuses prove radio teardown. A local
/// Failed state, Created, or an unavailable status is not evidence of Stop.
#[cfg(any(windows, test))]
fn confirm_terminal_stop(
    mut status: impl FnMut() -> Result<PublisherStatus, LifecycleError>,
    timeout: std::time::Duration,
) -> Result<PublisherStatus, LifecycleError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match status() {
            Ok(terminal @ (PublisherStatus::Stopped | PublisherStatus::Aborted)) => return Ok(terminal),
            _ if std::time::Instant::now() >= deadline => return Err(LifecycleError::new(
                LifecycleErrorKind::StopUncertain, "stop_confirmation", "publisher terminal status not confirmed; ownership retained")),
            _ => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

impl Default for LifecycleState {
    fn default() -> Self {
        Self::Idle
    }
}

#[derive(Default)]
struct Inner {
    snapshot: LifecycleSnapshot,
    callbacks: Vec<LifecycleCallback>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("snapshot", &self.snapshot)
            .field("callbacks", &self.callbacks.len())
            .finish()
    }
}

fn make_event(snapshot: &LifecycleSnapshot, detail: Option<String>) -> LifecycleEvent {
    LifecycleEvent {
        generation: snapshot.generation,
        state: snapshot.state,
        status: snapshot.status,
        adapter: snapshot.adapter.clone(),
        observed_channel: snapshot.observed_channel.clone(),
        effective_ssid: snapshot.effective_ssid.clone(),
        ap_interface_ready: snapshot.ap_interface_ready,
        ap_readiness_note: snapshot.ap_readiness_note.clone(),
        error: snapshot.last_error.clone(),
        detail,
    }
}

fn invoke_callbacks(callbacks: Vec<LifecycleCallback>, event: LifecycleEvent) {
    for cb in callbacks {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(event.clone())));
    }
}

/// Pure state machine used for synthetic tests and as the contract for platform
/// implementations. It does not touch WinRT APIs.
#[derive(Debug, Clone, Default)]
pub struct LifecycleStateMachine {
    inner: Arc<Mutex<Inner>>,
}

impl LifecycleStateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_callback(&self, cb: LifecycleCallback) {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        inner.callbacks.push(cb);
    }

    pub fn snapshot(&self) -> LifecycleSnapshot {
        self.inner.lock().expect("lifecycle mutex poisoned").snapshot.clone()
    }

    fn mutate_and_emit<F>(&self, f: F)
    where
        F: FnOnce(&mut LifecycleSnapshot) -> Option<String>,
    {
        let (callbacks, event) = {
            let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
            let detail = f(&mut inner.snapshot);
            let event = make_event(&inner.snapshot, detail);
            (inner.callbacks.clone(), event)
        };
        invoke_callbacks(callbacks, event);
    }

    pub fn set_adapter(&self, adapter: AdapterIdentity) {
        self.mutate_and_emit(|snap| {
            snap.adapter = adapter;
            Some("adapter identified".to_string())
        });
    }

    pub fn set_effective_credentials(&self, ssid: Option<String>, passphrase: Option<String>) {
        self.mutate_and_emit(|snap| {
            snap.effective_ssid = ssid;
            snap.effective_passphrase = passphrase;
            Some("effective credentials updated".to_string())
        });
    }

    pub fn set_observed_channel(&self, channel: ObservedChannel) {
        self.mutate_and_emit(|snap| {
            snap.observed_channel = channel;
            Some("observed channel updated".to_string())
        });
    }

    /// Like set_observed_channel but only applies if generation matches.
    pub fn set_observed_channel_for_generation(&self, generation: u64, channel: ObservedChannel) -> bool {
        let mut applied = false;
        let (callbacks, event) = {
            let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
            if inner.snapshot.generation != generation || inner.snapshot.state != LifecycleState::Started {
                return false;
            }
            inner.snapshot.observed_channel = channel;
            applied = true;
            let event = make_event(&inner.snapshot, Some("observed channel updated".to_string()));
            (inner.callbacks.clone(), event)
        };
        if applied {
            invoke_callbacks(callbacks, event);
        }
        applied
    }

    pub fn begin_start(&self) -> Result<u64, LifecycleError> {
        let (callbacks, event, generation) = {
            let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
            match inner.snapshot.state {
                LifecycleState::Starting | LifecycleState::Started => {
                    return Err(LifecycleError::new(
                        LifecycleErrorKind::AlreadyStarted,
                        "start",
                        "publisher is already starting/started",
                    ))
                }
                LifecycleState::Stopping => {
                    return Err(LifecycleError::new(
                        LifecycleErrorKind::WinRt,
                        "start",
                        "publisher is stopping; wait for terminal stop before restarting",
                    ))
                }
                _ => {}
            }
            inner.snapshot.generation = inner.snapshot.generation.saturating_add(1);
            inner.snapshot.state = LifecycleState::Starting;
            inner.snapshot.status = None;
            inner.snapshot.observed_channel = ObservedChannel::default();
            inner.snapshot.last_error = None;
            inner.snapshot.started = false;
            inner.snapshot.ap_interface_ready = false;
            inner.snapshot.ap_readiness_note = Some(
                "AP interface not correlated; readiness fail-closed until explicitly proven".to_string(),
            );
            let event = make_event(&inner.snapshot, Some("start requested".to_string()));
            let generation = inner.snapshot.generation;
            (inner.callbacks.clone(), event, generation)
        };
        invoke_callbacks(callbacks, event);
        Ok(generation)
    }

    pub fn begin_stop(&self) -> Result<u64, LifecycleError> {
        let (callbacks, event, generation) = {
            let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
            let generation = inner.snapshot.generation;
            match inner.snapshot.state {
                LifecycleState::Started | LifecycleState::Starting | LifecycleState::Failed => {
                    inner.snapshot.state = LifecycleState::Stopping;
                    inner.snapshot.started = false;
                    inner.snapshot.ap_interface_ready = false;
                    let event = make_event(&inner.snapshot, Some("stop requested".to_string()));
                    (inner.callbacks.clone(), event, generation)
                }
                LifecycleState::Idle | LifecycleState::Stopped => {
                    inner.snapshot.started = false;
                    inner.snapshot.state = LifecycleState::Stopped;
                    inner.snapshot.ap_interface_ready = false;
                    inner.snapshot.observed_channel = ObservedChannel::default();
                    let event = make_event(&inner.snapshot, Some("stop no-op".to_string()));
                    (inner.callbacks.clone(), event, generation)
                }
                LifecycleState::Stopping => {
                    return Ok(generation);
                }
            }
        };
        invoke_callbacks(callbacks, event);
        Ok(generation)
    }

    /// Apply a publisher status for the given generation. Returns false if the event is stale.
    pub fn apply_publisher_status_for_generation(&self, generation: u64, status: PublisherStatus) -> bool {
        let (callbacks, event) = {
            let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
            if inner.snapshot.generation != generation {
                return false;
            }
            // Delayed events cannot revive a stopped or failed generation.
            if status == PublisherStatus::Started
                && !matches!(inner.snapshot.state, LifecycleState::Starting | LifecycleState::Started)
            {
                return false;
            }
            // Created is not authoritative stop confirmation.
            if status == PublisherStatus::Created {
                return false;
            }
            inner.snapshot.status = Some(status);
            if status != PublisherStatus::Started {
                inner.snapshot.ap_interface_ready = false;
                inner.snapshot.observed_channel = ObservedChannel::default();
            }
            match status {
                PublisherStatus::Started => {
                    inner.snapshot.started = true;
                    inner.snapshot.last_error = None;
                    inner.snapshot.state = LifecycleState::Started;
                    let event = make_event(&inner.snapshot, Some("publisher started".to_string()));
                    (inner.callbacks.clone(), event)
                }
                PublisherStatus::Stopped | PublisherStatus::Created => {
                    inner.snapshot.started = false;
                    inner.snapshot.state = LifecycleState::Stopped;
                    let event = make_event(&inner.snapshot, Some("publisher stopped".to_string()));
                    (inner.callbacks.clone(), event)
                }
                PublisherStatus::Aborted => {
                    inner.snapshot.started = false;
                    inner.snapshot.state = LifecycleState::Failed;
                    inner.snapshot.last_error = Some(LifecycleError::new(
                        LifecycleErrorKind::WinRt,
                        "status_changed",
                        "publisher reported Aborted",
                    ));
                    let event = make_event(&inner.snapshot, Some("lifecycle failure".to_string()));
                    (inner.callbacks.clone(), event)
                }
                PublisherStatus::Unknown(v) => {
                    inner.snapshot.started = false;
                    inner.snapshot.state = LifecycleState::Failed;
                    inner.snapshot.last_error = Some(LifecycleError::new(
                        LifecycleErrorKind::WinRt,
                        "status_changed",
                        format!("publisher reported unknown status {v}"),
                    ));
                    let event = make_event(&inner.snapshot, Some("lifecycle failure".to_string()));
                    (inner.callbacks.clone(), event)
                }
            }
        };
        invoke_callbacks(callbacks, event);
        true
    }

    pub fn fail(&self, err: LifecycleError) {
        self.fail_for_generation(None, err);
    }

    pub fn fail_for_generation(&self, generation: Option<u64>, err: LifecycleError) -> bool {
        let (callbacks, event) = {
            let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
            if let Some(g) = generation {
                if inner.snapshot.generation != g {
                    return false;
                }
            }
            inner.snapshot.started = false;
            inner.snapshot.state = LifecycleState::Failed;
            inner.snapshot.ap_interface_ready = false;
            inner.snapshot.observed_channel = ObservedChannel::default();
            inner.snapshot.last_error = Some(err);
            let event = make_event(&inner.snapshot, Some("lifecycle failure".to_string()));
            (inner.callbacks.clone(), event)
        };
        invoke_callbacks(callbacks, event);
        true
    }
}

/// Validate config before start. Channel pinning is not supported.
pub fn validate_config(config: &LegacyApConfig) -> Result<(), LifecycleError> {
    if let Some(ssid) = &config.ssid {
        if ssid.is_empty() {
            return Err(LifecycleError::new(
                LifecycleErrorKind::InvalidConfig,
                "validate_config",
                "SSID must not be empty when provided; omit it to use Windows random DIRECT-* SSID",
            ));
        }
        if ssid.len() > 32 {
            return Err(LifecycleError::new(
                LifecycleErrorKind::InvalidConfig,
                "validate_config",
                "SSID must be <= 32 octets/chars for legacy Wi-Fi settings",
            ));
        }
    }
    if let Some(passphrase) = &config.passphrase {
        let len = passphrase.chars().count();
        if !(8..=63).contains(&len) {
            return Err(LifecycleError::new(
                LifecycleErrorKind::InvalidConfig,
                "validate_config",
                "passphrase must be 8..=63 characters when provided",
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;
    use windows::core::HSTRING;
    use windows::Devices::Enumeration::DeviceInformation;
    use windows::Devices::WiFi::WiFiAdapter;
    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementPublisher, WiFiDirectAdvertisementPublisherStatus,
        WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::WiFi::{
        wlan_intf_opcode_channel_number, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
        WlanOpenHandle, WlanQueryInterface, WLAN_API_VERSION_2_0, WLAN_INTERFACE_INFO_LIST,
    };

    fn hr(err: &windows::core::Error) -> Option<u32> {
        Some(err.code().0 as u32)
    }

    fn winrt_err(kind: LifecycleErrorKind, stage: &'static str, err: windows::core::Error) -> LifecycleError {
        let mut e = LifecycleError::new(kind, stage, format!("{err}"));
        if let Some(h) = hr(&err) {
            e = e.with_hresult(h);
        }
        e
    }

    fn map_status(status: WiFiDirectAdvertisementPublisherStatus) -> PublisherStatus {
        // windows 0.58 exposes WinRT enums as i32-compatible via .0 in some cases; use match on known values.
        let raw = status.0;
        PublisherStatus::from_i32(raw)
    }

    fn observe_channel_best_effort() -> ObservedChannel {
        // Best-effort only: WlanQueryInterface reports per WLAN interface channel.
        // We cannot reliably correlate a WLAN interface to the Wi-Fi Direct GO
        // without OS-specific correlation; reporting a wrong home STA channel is worse
        // than unknown. Also channel number alone is ambiguous across bands in general.
        unsafe {
            let mut negotiated: u32 = 0;
            let mut handle: HANDLE = HANDLE::default();
            let rc = WlanOpenHandle(WLAN_API_VERSION_2_0, None, &mut negotiated, &mut handle);
            if rc != 0 {
                return ObservedChannel {
                    note: Some(format!("WlanOpenHandle failed: WIN32_ERROR({rc}); channel not observed")),
                    ..Default::default()
                };
            }
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            let rc = WlanEnumInterfaces(handle, None, &mut list);
            if rc != 0 || list.is_null() {
                let _ = WlanCloseHandle(handle, None);
                return ObservedChannel {
                    note: Some(format!("WlanEnumInterfaces failed: WIN32_ERROR({rc}); channel not observed")),
                    ..Default::default()
                };
            }
            let count = (*list).dwNumberOfItems as usize;
            let first = &(*list).InterfaceInfo as *const _ as *const windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO;
            let mut candidates: Vec<(u32, String)> = Vec::new();
            for i in 0..count {
                let info = &*first.add(i);
                let mut data_size: u32 = 0;
                let mut data: *mut c_void = std::ptr::null_mut();
                let rc = WlanQueryInterface(
                    handle,
                    &info.InterfaceGuid,
                    wlan_intf_opcode_channel_number,
                    None,
                    &mut data_size,
                    &mut data,
                    None,
                );
                if rc == 0 && !data.is_null() && data_size as usize >= std::mem::size_of::<u32>() {
                    let channel = *(data as *const u32);
                    if channel > 0 {
                        candidates.push((channel, format!("{:?}", info.InterfaceGuid)));
                    }
                }
                if !data.is_null() {
                    WlanFreeMemory(data);
                }
            }
            WlanFreeMemory(list as *const c_void);
            let _ = WlanCloseHandle(handle, None);

            match candidates.len() {
                0 => ObservedChannel {
                    note: Some("no WLAN interface channel observed".to_string()),
                    ..Default::default()
                },
                1 => {
                    let (channel, iface) = &candidates[0];
                    ObservedChannel {
                        channel: Some(*channel),
                        frequency_mhz: None,
                        band: None,
                        source: Some("WlanQueryInterface(wlan_intf_opcode_channel_number)".to_string()),
                        note: Some(format!(
                            "uncorrelated WLAN interface {iface} reported channel {channel}; not proven to be the Wi-Fi Direct GO; frequency/band omitted because channel number alone is ambiguous across bands"
                        )),
                        correlated: false,
                    }
                }
                _ => ObservedChannel {
                    note: Some(format!(
                        "multiple WLAN interface channels observed ({:?}); cannot safely attribute to Wi-Fi Direct GO",
                        candidates
                    )),
                    ..Default::default()
                },
            }
        }
    }

    fn channel_to_freq_mhz(channel: u32) -> Option<u32> {
        match channel {
            1..=13 => Some(2407 + channel * 5),
            14 => Some(2484),
            32..=177 => Some(5000 + channel * 5),
            _ => None,
        }
    }

    fn band_for_freq(freq_mhz: u32) -> &'static str {
        if (2400..=2500).contains(&freq_mhz) {
            "2.4GHz"
        } else if (5000..=5900).contains(&freq_mhz) {
            "5GHz"
        } else if (5925..=7125).contains(&freq_mhz) {
            "6GHz"
        } else {
            "unknown"
        }
    }

    fn identify_adapter(config: &LegacyApConfig) -> Result<AdapterIdentity, LifecycleError> {
        let explicit = config.adapter_id.is_some();
        if let Some(requested) = &config.adapter_id {
            // Best-effort validation: check Wi-Fi adapter device selector, not arbitrary interfaces.
            let selector = WiFiAdapter::GetDeviceSelector()
                .map_err(|e| winrt_err(LifecycleErrorKind::AdapterUnavailable, "identify_adapter", e))?;
            let found = DeviceInformation::FindAllAsyncAqsFilter(&selector)
                .map_err(|e| winrt_err(LifecycleErrorKind::AdapterUnavailable, "identify_adapter", e))?
                .get()
                .map_err(|e| winrt_err(LifecycleErrorKind::AdapterUnavailable, "identify_adapter", e))?;
            let mut matched = None;
            for i in 0..found.Size().unwrap_or(0) {
                if let Ok(item) = found.GetAt(i) {
                    let id = item.Id().map(|s| s.to_string()).unwrap_or_default();
                    if id == *requested {
                        let name = item.Name().map(|s| s.to_string()).ok();
                        matched = Some(AdapterIdentity {
                            id: Some(id),
                            description: name.map(|n| format!("{n} (requested Wi-Fi adapter; WinRT publisher is not adapter-bound by public API)")),
                            explicit: true,
                            wifi_direct_supported: None,
                        });
                        break;
                    }
                }
            }
            if let Some(m) = matched {
                return Ok(m);
            }
            return Err(LifecycleError::new(
                LifecycleErrorKind::AdapterUnavailable,
                "identify_adapter",
                format!("requested adapter ID not found among Wi-Fi adapters: {requested}"),
            ));
        }

        // Default path: report Wi-Fi adapter presence. Publisher itself is system-selected.
        let adapters = WiFiAdapter::FindAllAdaptersAsync()
            .map_err(|e| winrt_err(LifecycleErrorKind::AdapterUnavailable, "identify_adapter", e))?
            .get()
            .map_err(|e| winrt_err(LifecycleErrorKind::AdapterUnavailable, "identify_adapter", e))?;
        if adapters.Size().unwrap_or(0) == 0 {
            return Err(LifecycleError::new(
                LifecycleErrorKind::AdapterUnavailable,
                "identify_adapter",
                "no Wi-Fi adapters found",
            ));
        }
        Ok(AdapterIdentity {
            id: None,
            description: Some(
                "Wi-Fi adapter(s) present; WinRT WiFiDirectAdvertisementPublisher is not adapter-bound by public API; actual AP interface not identified"
                    .to_string(),
            ),
            explicit: false,
            wifi_direct_supported: None,
        })
    }

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    // One publisher/retirement owner per process. An uncertain stop must not
    // permit a second AP or accumulate unbounded detached cleanup workers.
    static PUBLISHER_SLOT: AtomicBool = AtomicBool::new(false);
    struct PublisherSlot { release_allowed: bool }
    impl PublisherSlot {
        fn acquire() -> Result<Self, LifecycleError> {
            PUBLISHER_SLOT.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .map(|_| Self { release_allowed: true })
                .map_err(|_| LifecycleError::new(LifecycleErrorKind::StopUncertain, "create_publisher", "previous publisher still owned or retiring"))
        }
    }
    impl Drop for PublisherSlot {
        fn drop(&mut self) {
            if self.release_allowed { PUBLISHER_SLOT.store(false, Ordering::Release); }
        }
    }

    struct PublisherOwner {
        publisher: WiFiDirectAdvertisementPublisher,
        state: LifecycleStateMachine,
        status_token: Option<i64>,
        // Set BEFORE calling Start, including uncertain Start failures.
        needs_stop: bool,
        slot: PublisherSlot,
    }
    impl PublisherOwner {
        fn confirm_stop(&mut self) -> Result<(), LifecycleError> {
            if !self.needs_stop { return Ok(()); }
            let generation = self.state.begin_stop()?;
            // A Stop HRESULT is not itself proof of success or failure. Poll
            // actual status, not callbacks or the locally Failed state.
            let stop_result = self.publisher.Stop();
            let status = confirm_terminal_stop(|| {
                self.publisher.Status().map(map_status)
                    .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "publisher_status", e))
            }, Duration::from_secs(2)).map_err(|err| {
                match stop_result {
                    Ok(()) => err,
                    Err(e) => winrt_err(LifecycleErrorKind::StopUncertain, "stop_unconfirmed", e),
                }
            })?;
            self.needs_stop = false;
            self.state.apply_publisher_status_for_generation(generation, status);
            Ok(())
        }
        fn cleanup(&mut self) -> Result<(), LifecycleError> {
            self.confirm_stop()?;
            if let Some(token) = self.status_token {
                self.publisher.RemoveStatusChanged(windows::Foundation::EventRegistrationToken { Value: token })
                    .map_err(|e| winrt_err(LifecycleErrorKind::Cleanup, "remove_status_changed", e))?;
                self.status_token = None;
            }
            self.slot.release_allowed = true;
            Ok(())
        }
    }

    // Allocate and initialize the supervisor before Start is possible. It
    // receives the publisher together with its exclusive slot. On Drop it
    // retries uncertain cleanup rather than discarding the owner.
    fn retirement_worker() -> Result<mpsc::Sender<PublisherOwner>, LifecycleError> {
        let (tx, rx) = mpsc::channel::<PublisherOwner>();
        let (ready, init) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("catplay-wifi-direct-retire".into()).spawn(move || {
            let result = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "retirement_runtime", e));
            let initialized = result.is_ok();
            let _ = ready.send(result);
            if !initialized { return; }
            if let Ok(mut owner) = rx.recv() {
                let mut warned = false;
                loop {
                    match owner.cleanup() {
                        Ok(()) => break,
                        Err(err) => {
                            if !warned { eprintln!("Wi-Fi Direct cleanup unconfirmed; retaining publisher: {err}"); warned = true; }
                            std::thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
                drop(owner);
            }
            unsafe { RoUninitialize(); }
        }).map_err(|e| LifecycleError::new(LifecycleErrorKind::Cleanup, "retirement_worker", e.to_string()))?;
        init.recv_timeout(Duration::from_secs(2)).map_err(|_| LifecycleError::new(LifecycleErrorKind::Cleanup, "retirement_worker", "WinRT cleanup owner initialization unconfirmed"))??;
        Ok(tx)
    }

    pub struct WindowsLegacyApLifecycle {
        state: LifecycleStateMachine,
        owner: Option<PublisherOwner>,
        retire: Option<mpsc::Sender<PublisherOwner>>,
        cleaned_up: bool,
    }

    impl fmt::Debug for WindowsLegacyApLifecycle {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("WindowsLegacyApLifecycle")
                .field("snapshot", &self.state.snapshot())
                .finish()
        }
    }

    impl WindowsLegacyApLifecycle {
        pub fn new(config: &LegacyApConfig) -> Result<Self, LifecycleError> {
            validate_config(config)?;
            let slot = PublisherSlot::acquire()?;
            let retire = retirement_worker()?;
            let adapter = identify_adapter(config)?;
            let state = LifecycleStateMachine::new();
            state.set_adapter(adapter);

            let publisher = WiFiDirectAdvertisementPublisher::new()
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "create_publisher", e))?;

            let adv = publisher
                .Advertisement()
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "advertisement", e))?;
            adv.SetIsAutonomousGroupOwnerEnabled(config.autonomous_group_owner)
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "set_autonomous_go", e))?;
            let legacy = adv.LegacySettings().map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "legacy_settings", e))?;
            legacy.SetIsEnabled(true).map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "legacy_set_enabled", e))?;
            if let Some(ssid) = &config.ssid {
                legacy.SetSsid(&HSTRING::from(ssid)).map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "legacy_set_ssid", e))?;
            }
            if let Some(passphrase) = &config.passphrase {
                let pass = windows::Security::Credentials::PasswordCredential::new()
                    .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "password_credential_new", e))?;
                pass.SetPassword(&HSTRING::from(passphrase))
                    .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "password_credential_set", e))?;
                legacy
                    .SetPassphrase(&pass)
                    .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "legacy_set_passphrase", e))?;
            }
            let effective_ssid = legacy.Ssid().ok().map(|s| s.to_string());
            let effective_passphrase = legacy.Passphrase().ok().and_then(|c| c.Password().ok()).map(|s| s.to_string());
            state.set_effective_credentials(effective_ssid, effective_passphrase);

            let owner = PublisherOwner { publisher, state: state.clone(), status_token: None, needs_stop: false, slot };
            Ok(Self { state, owner: Some(owner), retire: Some(retire), cleaned_up: false })
        }

        fn register_status_handler_for_generation(&mut self, generation: u64) -> Result<(), LifecycleError> {
            let owner = self.owner.as_mut().ok_or_else(|| LifecycleError::new(LifecycleErrorKind::Cleanup, "register_status_changed", "publisher no longer owned"))?;
            // Remove previous handler if present (best-effort; keep token on failure).
            if let Some(token) = owner.status_token.take() {
                if let Err(e) = owner.publisher.RemoveStatusChanged(windows::Foundation::EventRegistrationToken { Value: token }) {
                    owner.status_token = Some(token);
                    return Err(winrt_err(LifecycleErrorKind::Cleanup, "remove_status_changed", e));
                }
            }
            let state = self.state.clone();
            let handler = TypedEventHandler::<
                WiFiDirectAdvertisementPublisher,
                WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
            >::new(move |_sender, args| {
                if let Some(args) = args.as_ref() {
                    if let Ok(status) = args.Status() {
                        let mapped = map_status(status);
                        let applied = state.apply_publisher_status_for_generation(generation, mapped);
                        if applied && mapped == PublisherStatus::Started {
                            let channel = observe_channel_best_effort();
                            let _ = state.set_observed_channel_for_generation(generation, channel);
                        }
                    }
                    if let Ok(err) = args.Error() {
                        let raw = err.0;
                        if raw != 0 {
                            let _ = state.fail_for_generation(
                                Some(generation),
                                LifecycleError::new(
                                    LifecycleErrorKind::WinRt,
                                    "status_changed_error",
                                    format!("WiFiDirectError code {raw}"),
                                ),
                            );
                        }
                    }
                }
                Ok(())
            });
            let token = owner.publisher
                .StatusChanged(&handler)
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "register_status_changed", e))?;
            owner.slot.release_allowed = false;
            owner.status_token = Some(token.Value);
            Ok(())
        }

        pub fn snapshot(&self) -> LifecycleSnapshot {
            self.state.snapshot()
        }

        pub fn register_callback(&self, cb: LifecycleCallback) {
            self.state.register_callback(cb);
        }

        /// Starts advertisement. This performs a live radio action on Windows.
        /// Callers must not invoke this in synthetic tests.
        pub fn start(&mut self) -> Result<(), LifecycleError> {
            if self.cleaned_up {
                return Err(LifecycleError::new(
                    LifecycleErrorKind::Cleanup,
                    "start",
                    "lifecycle was cleaned up; recreate WindowsLegacyApLifecycle before restarting",
                ));
            }
            if self.owner.as_ref().is_some_and(|owner| owner.needs_stop) {
                return Err(LifecycleError::new(LifecycleErrorKind::StopUncertain, "start", "previous Start not terminally stopped"));
            }
            let generation = self.state.begin_start()?;
            if let Err(err) = self.register_status_handler_for_generation(generation) {
                let _ = self.state.fail_for_generation(Some(generation), err.clone());
                return Err(err);
            }
            let owner = self.owner.as_mut().expect("publisher owned until cleanup");
            owner.slot.release_allowed = false;
            owner.needs_stop = true;
            if let Err(e) = owner.publisher.Start() {
                let err = winrt_err(LifecycleErrorKind::WinRt, "start", e);
                let _ = self.state.fail_for_generation(Some(generation), err.clone());
                return Err(err);
            }
            Ok(())
        }

        /// Request stop and wait boundedly for actual terminal status.
        pub fn stop(&mut self) -> Result<(), LifecycleError> {
            match self.owner.as_mut() {
                Some(owner) => owner.confirm_stop(),
                None => Ok(()),
            }
        }

        /// Best-effort observed channel refresh. Does not pin channel.
        pub fn refresh_observed_channel(&self) {
            let snap = self.state.snapshot();
            let channel = observe_channel_best_effort();
            let _ = self.state.set_observed_channel_for_generation(snap.generation, channel);
        }

        /// Idempotent explicit cleanup. A failed cleanup retains the publisher
        /// and registration for retry; Start is prohibited after cleanup begins.
        pub fn cleanup(&mut self) -> Result<(), LifecycleError> {
            self.cleaned_up = true;
            if let Some(owner) = self.owner.as_mut() { owner.cleanup()?; }
            self.owner.take();
            self.retire.take();
            Ok(())
        }
    }

    impl Drop for WindowsLegacyApLifecycle {
        fn drop(&mut self) {
            // No radio call or wait from Drop. The initialized, single-slot
            // owner receives the actual publisher and retries until terminal.
            if let Some(owner) = self.owner.take() {
                if let Some(retire) = self.retire.take() {
                    if let Err(err) = retire.send(owner) {
                        // Defensive invariant: preserve ownership and fail closed
                        // if the prestarted cleanup worker unexpectedly died.
                        eprintln!("Wi-Fi Direct retirement owner unavailable; refusing replacement publisher");
                        std::mem::forget(err.0);
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
pub use windows_impl::WindowsLegacyApLifecycle;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn terminal_stop_waits_through_created_started_and_query_error() {
        let mut statuses = [Ok(PublisherStatus::Created), Ok(PublisherStatus::Started), Err(LifecycleError::new(LifecycleErrorKind::WinRt, "query", "synthetic")), Ok(PublisherStatus::Stopped)].into_iter();
        let result = confirm_terminal_stop(|| statuses.next().expect("unexpected poll"), std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(result, PublisherStatus::Stopped);
    }

    #[test]
    fn terminal_stop_times_out_without_authoritative_terminal() {
        for status in [PublisherStatus::Created, PublisherStatus::Started, PublisherStatus::Unknown(99)] {
            let err = confirm_terminal_stop(|| Ok(status), std::time::Duration::from_millis(15)).unwrap_err();
            assert_eq!(err.kind, LifecycleErrorKind::StopUncertain);
        }
    }

    #[test]
    fn terminal_stop_accepts_authoritative_aborted() {
        assert_eq!(confirm_terminal_stop(|| Ok(PublisherStatus::Aborted), std::time::Duration::ZERO).unwrap(), PublisherStatus::Aborted);
    }

    #[test]
    fn validate_config_rejects_empty_ssid() {
        let cfg = LegacyApConfig { ssid: Some(String::new()), ..Default::default() };
        let err = validate_config(&cfg).expect_err("empty ssid should fail");
        assert_eq!(err.kind, LifecycleErrorKind::InvalidConfig);
    }

    #[test]
    fn validate_config_rejects_short_passphrase() {
        let cfg = LegacyApConfig { passphrase: Some("short".to_string()), ..Default::default() };
        let err = validate_config(&cfg).expect_err("short passphrase should fail");
        assert_eq!(err.kind, LifecycleErrorKind::InvalidConfig);
    }

    #[test]
    fn validate_config_accepts_defaults() {
        validate_config(&LegacyApConfig::default()).expect("default config should be valid");
    }

    #[test]
    fn state_machine_reports_started_and_channel() {
        let sm = LifecycleStateMachine::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        sm.register_callback(Arc::new(move |_ev| {
            hits2.fetch_add(1, Ordering::SeqCst);
        }));
        sm.set_adapter(AdapterIdentity {
            id: Some("adapter-1".to_string()),
            description: Some("test adapter".to_string()),
            explicit: true,
            wifi_direct_supported: Some(true),
        });
        let g = sm.begin_start().expect("start");
        sm.apply_publisher_status_for_generation(g, PublisherStatus::Started);
        sm.set_observed_channel(ObservedChannel {
            channel: Some(6),
            frequency_mhz: Some(2437),
            band: Some("2.4GHz".to_string()),
            source: Some("test".to_string()),
            note: None,
            correlated: true,
        });
        let snap = sm.snapshot();
        assert_eq!(snap.state, LifecycleState::Started);
        assert_eq!(snap.status, Some(PublisherStatus::Started));
        assert!(snap.started);
        assert_eq!(snap.adapter.id.as_deref(), Some("adapter-1"));
        assert!(snap.observed_channel.is_observed());
        assert_eq!(snap.observed_channel.channel, Some(6));
        assert!(hits.load(Ordering::SeqCst) >= 4);
    }

    #[test]
    fn state_machine_aborted_becomes_failed() {
        let sm = LifecycleStateMachine::new();
        let g = sm.begin_start().expect("start");
        sm.apply_publisher_status_for_generation(g, PublisherStatus::Aborted);
        let snap = sm.snapshot();
        assert_eq!(snap.state, LifecycleState::Failed);
        assert!(!snap.started);
        let err = snap.last_error.expect("aborted should record error");
        assert_eq!(err.kind, LifecycleErrorKind::WinRt);
    }

    #[test]
    fn stop_noop_when_idle() {
        let sm = LifecycleStateMachine::new();
        sm.begin_stop().expect("stop should be safe no-op");
        let snap = sm.snapshot();
        assert_eq!(snap.state, LifecycleState::Stopped);
        assert!(!snap.started);
    }

    #[test]
    fn channel_report_without_pinning_is_allowed() {
        let channel = ObservedChannel {
            channel: Some(11),
            frequency_mhz: Some(2462),
            band: Some("2.4GHz".to_string()),
            source: Some("WlanQueryInterface".to_string()),
            note: Some("best-effort".to_string()),
            correlated: true,
        };
        assert!(channel.is_observed());
        let uncorrelated = ObservedChannel {
            channel: Some(11),
            source: Some("WlanQueryInterface".to_string()),
            note: Some("uncorrelated".to_string()),
            ..Default::default()
        };
        assert!(!uncorrelated.is_observed());
        assert!(uncorrelated.is_uncorrelated_candidate());
        // No config field for channel pinning exists; this is intentional.
        let cfg = LegacyApConfig::default();
        assert_eq!(cfg.adapter_id, None);
    }

    #[test]
    fn callback_can_snapshot_without_deadlock() {
        let sm = LifecycleStateMachine::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sm2 = sm.clone();
        let seen2 = seen.clone();
        sm.register_callback(Arc::new(move |ev| {
            let snap = sm2.snapshot();
            seen2.lock().unwrap().push((ev.state, snap.state));
        }));
        let g = sm.begin_start().expect("start");
        sm.apply_publisher_status_for_generation(g, PublisherStatus::Started);
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 2);
        assert!(seen.iter().any(|(ev, snap)| *ev == LifecycleState::Started && *snap == LifecycleState::Started));
    }

    #[test]
    fn stale_generation_status_is_ignored() {
        let sm = LifecycleStateMachine::new();
        let g1 = sm.begin_start().expect("start");
        sm.begin_stop().expect("stop");
        sm.apply_publisher_status_for_generation(g1, PublisherStatus::Stopped);
        let g2 = sm.begin_start().expect("restart");
        assert!(g2 > g1);
        assert!(!sm.apply_publisher_status_for_generation(g1, PublisherStatus::Started));
        assert!(sm.apply_publisher_status_for_generation(g2, PublisherStatus::Started));
        assert_eq!(sm.snapshot().state, LifecycleState::Started);
    }

    #[test]
    fn late_started_while_stopping_is_fenced() {
        let sm = LifecycleStateMachine::new();
        let g = sm.begin_start().expect("start");
        sm.begin_stop().expect("stop");
        // late started for same generation should not override stopping
        sm.apply_publisher_status_for_generation(g, PublisherStatus::Started);
        let snap = sm.snapshot();
        assert_eq!(snap.state, LifecycleState::Stopping);
        assert!(!snap.started);
        // terminal stopped should be honored
        sm.apply_publisher_status_for_generation(g, PublisherStatus::Stopped);
        assert_eq!(sm.snapshot().state, LifecycleState::Stopped);
    }

    #[test]
    fn terminal_generation_cannot_be_resurrected_by_late_started() {
        let sm = LifecycleStateMachine::new();
        let g = sm.begin_start().unwrap();
        assert!(sm.apply_publisher_status_for_generation(g, PublisherStatus::Started));
        sm.begin_stop().unwrap();
        assert!(!sm.snapshot().started);
        assert!(sm.apply_publisher_status_for_generation(g, PublisherStatus::Stopped));
        assert!(!sm.apply_publisher_status_for_generation(g, PublisherStatus::Started));
        assert_eq!(sm.snapshot().state, LifecycleState::Stopped);
        assert!(!sm.snapshot().started);
        assert!(!sm.set_observed_channel_for_generation(g, ObservedChannel {
            channel: Some(6), correlated: true, ..Default::default()
        }));
    }

    #[test]
    fn created_is_not_terminal_stop_confirmation() {
        let sm = LifecycleStateMachine::new();
        let g = sm.begin_start().unwrap();
        assert!(!sm.apply_publisher_status_for_generation(g, PublisherStatus::Created));
        assert_eq!(sm.snapshot().state, LifecycleState::Starting);
        sm.begin_stop().unwrap();
        assert!(!sm.apply_publisher_status_for_generation(g, PublisherStatus::Created));
        assert_eq!(sm.snapshot().state, LifecycleState::Stopping);
    }

    #[test]
    fn failed_generation_cannot_be_resurrected() {
        let sm = LifecycleStateMachine::new();
        let g = sm.begin_start().unwrap();
        sm.fail_for_generation(Some(g), LifecycleError::new(
            LifecycleErrorKind::WinRt, "register_status_changed", "registration failed"
        ));
        assert!(!sm.apply_publisher_status_for_generation(g, PublisherStatus::Started));
        assert_eq!(sm.snapshot().state, LifecycleState::Failed);
    }

    #[test]
    fn passphrase_is_redacted_in_debug() {
        let cfg = LegacyApConfig {
            ssid: Some("ssid".into()),
            passphrase: Some("supersecret".into()),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("supersecret"));
        assert!(dbg.contains("<redacted>"));
        let sm = LifecycleStateMachine::new();
        sm.set_effective_credentials(Some("ssid".into()), Some("supersecret".into()));
        let snap_dbg = format!("{:?}", sm.snapshot());
        assert!(!snap_dbg.contains("supersecret"));
        assert_eq!(sm.snapshot().effective_passphrase(), Some("supersecret"));
    }
}
