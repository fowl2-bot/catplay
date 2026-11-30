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
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

impl ObservedChannel {
    pub fn is_observed(&self) -> bool {
        self.channel.is_some() || self.frequency_mhz.is_some()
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
    pub state: LifecycleState,
    pub status: Option<PublisherStatus>,
    pub adapter: AdapterIdentity,
    pub observed_channel: ObservedChannel,
    pub error: Option<LifecycleError>,
    pub detail: Option<String>,
}

/// Callback invoked on state/status transitions.
pub type LifecycleCallback = Arc<dyn Fn(LifecycleEvent) + Send + Sync + 'static>;

/// A snapshot suitable for status/reporting surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LifecycleSnapshot {
    pub state: LifecycleState,
    pub status: Option<PublisherStatus>,
    pub adapter: AdapterIdentity,
    pub observed_channel: ObservedChannel,
    pub last_error: Option<LifecycleError>,
    pub started: bool,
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

impl Inner {
    fn emit(&mut self, detail: Option<String>) {
        let event = LifecycleEvent {
            state: self.snapshot.state,
            status: self.snapshot.status,
            adapter: self.snapshot.adapter.clone(),
            observed_channel: self.snapshot.observed_channel.clone(),
            error: self.snapshot.last_error.clone(),
            detail,
        };
        let callbacks = self.callbacks.clone();
        drop(callbacks.iter().map(|cb| cb(event.clone())).collect::<Vec<_>>());
    }

    fn transition(&mut self, state: LifecycleState, detail: impl Into<Option<String>>) {
        self.snapshot.state = state;
        self.emit(detail.into());
    }

    fn fail(&mut self, err: LifecycleError) {
        self.snapshot.state = LifecycleState::Failed;
        self.snapshot.last_error = Some(err);
        self.emit(Some("lifecycle failure".to_string()));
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

    pub fn set_adapter(&self, adapter: AdapterIdentity) {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        inner.snapshot.adapter = adapter;
        inner.emit(Some("adapter identified".to_string()));
    }

    pub fn set_observed_channel(&self, channel: ObservedChannel) {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        inner.snapshot.observed_channel = channel;
        inner.emit(Some("observed channel updated".to_string()));
    }

    pub fn begin_start(&self) -> Result<(), LifecycleError> {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        match inner.snapshot.state {
            LifecycleState::Starting | LifecycleState::Started => {
                return Err(LifecycleError::new(
                    LifecycleErrorKind::AlreadyStarted,
                    "start",
                    "publisher is already starting/started",
                ))
            }
            _ => {}
        }
        inner.snapshot.last_error = None;
        inner.snapshot.started = false;
        inner.transition(LifecycleState::Starting, Some("start requested".to_string()));
        Ok(())
    }

    pub fn begin_stop(&self) -> Result<(), LifecycleError> {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        match inner.snapshot.state {
            LifecycleState::Started | LifecycleState::Starting => {
                inner.transition(LifecycleState::Stopping, Some("stop requested".to_string()));
                Ok(())
            }
            LifecycleState::Idle | LifecycleState::Stopped | LifecycleState::Failed => {
                inner.snapshot.started = false;
                inner.transition(LifecycleState::Stopped, Some("stop no-op".to_string()));
                Ok(())
            }
            LifecycleState::Stopping => Ok(()),
        }
    }

    pub fn apply_publisher_status(&self, status: PublisherStatus) {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        inner.snapshot.status = Some(status);
        match status {
            PublisherStatus::Started => {
                inner.snapshot.started = true;
                inner.snapshot.last_error = None;
                inner.transition(LifecycleState::Started, Some("publisher started".to_string()));
            }
            PublisherStatus::Stopped | PublisherStatus::Created => {
                inner.snapshot.started = false;
                inner.transition(LifecycleState::Stopped, Some("publisher stopped".to_string()));
            }
            PublisherStatus::Aborted => {
                inner.snapshot.started = false;
                inner.fail(LifecycleError::new(
                    LifecycleErrorKind::WinRt,
                    "status_changed",
                    "publisher reported Aborted",
                ));
            }
            PublisherStatus::Unknown(v) => {
                inner.snapshot.started = false;
                inner.fail(LifecycleError::new(
                    LifecycleErrorKind::WinRt,
                    "status_changed",
                    format!("publisher reported unknown status {v}"),
                ));
            }
        }
    }

    pub fn fail(&self, err: LifecycleError) {
        let mut inner = self.inner.lock().expect("lifecycle mutex poisoned");
        inner.snapshot.started = false;
        inner.fail(err);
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
        unsafe {
            let mut negotiated: u32 = 0;
            let mut handle: HANDLE = HANDLE::default();
            let rc = WlanOpenHandle(WLAN_API_VERSION_2_0, None, &mut negotiated, &mut handle);
            if rc != 0 {
                return ObservedChannel {
                    note: Some(format!("WlanOpenHandle failed: WIN32_ERROR({rc})")),
                    ..Default::default()
                };
            }
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            let rc = WlanEnumInterfaces(handle, None, &mut list);
            if rc != 0 || list.is_null() {
                let _ = WlanCloseHandle(handle, None);
                return ObservedChannel {
                    note: Some(format!("WlanEnumInterfaces failed: WIN32_ERROR({rc})")),
                    ..Default::default()
                };
            }
            let count = (*list).dwNumberOfItems as usize;
            let first = &(*list).InterfaceInfo as *const _ as *const windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO;
            let mut observed = ObservedChannel {
                note: Some("no Wi-Fi Direct/hosted interface channel observed".to_string()),
                ..Default::default()
            };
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
                    WlanFreeMemory(data);
                    if channel > 0 {
                        let freq = channel_to_freq_mhz(channel);
                        observed = ObservedChannel {
                            channel: Some(channel),
                            frequency_mhz: freq,
                            band: freq.map(band_for_freq).map(str::to_string),
                            source: Some("WlanQueryInterface(wlan_intf_opcode_channel_number)".to_string()),
                            note: Some(format!(
                                "observed from WLAN interface {:?}; verify it corresponds to the active Wi-Fi Direct GO",
                                info.InterfaceGuid
                            )),
                        };
                        break;
                    }
                } else if !data.is_null() {
                    WlanFreeMemory(data);
                }
            }
            WlanFreeMemory(list as *const c_void);
            let _ = WlanCloseHandle(handle, None);
            observed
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
            // Best-effort validation via DeviceInformation. WiFiDirectAdvertisementPublisher does not bind to adapter.
            let aqs = "System.Devices.InterfaceEnabled:=System.StructuredQueryType.Boolean#True";
            let found = DeviceInformation::FindAllAsyncAqsFilter(&HSTRING::from(aqs))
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
                            description: name,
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
                format!("requested adapter ID not found: {requested}"),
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
        let _first = adapters.GetAt(0).map_err(|e| winrt_err(LifecycleErrorKind::AdapterUnavailable, "identify_adapter", e))?;
        Ok(AdapterIdentity {
            id: config.adapter_id.clone(),
            description: Some("default/system-selected Wi-Fi adapter present; WinRT WiFiDirectAdvertisementPublisher is not adapter-bound by public API".to_string()),
            explicit,
            wifi_direct_supported: Some(true),
        })
    }

    pub struct WindowsLegacyApLifecycle {
        state: LifecycleStateMachine,
        publisher: WiFiDirectAdvertisementPublisher,
        status_token: Option<i64>,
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
            let adapter = identify_adapter(config)?;
            let state = LifecycleStateMachine::new();
            state.set_adapter(adapter);

            let publisher = WiFiDirectAdvertisementPublisher::new()
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "create_publisher", e))?;

            // Configure advertisement/legacy settings without starting.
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

            let mut lifecycle = Self { state, publisher, status_token: None };
            lifecycle.register_status_handler()?;
            Ok(lifecycle)
        }

        fn register_status_handler(&mut self) -> Result<(), LifecycleError> {
            let state = self.state.clone();
            let handler = TypedEventHandler::<
                WiFiDirectAdvertisementPublisher,
                WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
            >::new(move |_sender, args| {
                if let Some(args) = args.as_ref() {
                    if let Ok(status) = args.Status() {
                        let mapped = map_status(status);
                        state.apply_publisher_status(mapped);
                        if mapped == PublisherStatus::Started {
                            let channel = observe_channel_best_effort();
                            state.set_observed_channel(channel);
                        }
                    }
                    if let Ok(err) = args.Error() {
                        // WiFiDirectError is an enum; report as detail via failure only on non-success states.
                        let raw = err.0;
                        if raw != 0 {
                            state.fail(LifecycleError::new(
                                LifecycleErrorKind::WinRt,
                                "status_changed_error",
                                format!("WiFiDirectError code {raw}"),
                            ));
                        }
                    }
                }
                Ok(())
            });
            let token = self
                .publisher
                .StatusChanged(&handler)
                .map_err(|e| winrt_err(LifecycleErrorKind::WinRt, "register_status_changed", e))?;
            self.status_token = Some(token.Value);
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
        pub fn start(&self) -> Result<(), LifecycleError> {
            self.state.begin_start()?;
            self.publisher.Start().map_err(|e| {
                let err = winrt_err(LifecycleErrorKind::WinRt, "start", e);
                self.state.fail(err.clone());
                err
            })?;
            Ok(())
        }

        /// Stops advertisement. Safe to call even if not started.
        pub fn stop(&self) -> Result<(), LifecycleError> {
            self.state.begin_stop()?;
            self.publisher.Stop().map_err(|e| {
                let err = winrt_err(LifecycleErrorKind::WinRt, "stop", e);
                self.state.fail(err.clone());
                err
            })?;
            Ok(())
        }

        /// Best-effort observed channel refresh. Does not pin channel.
        pub fn refresh_observed_channel(&self) {
            self.state.set_observed_channel(observe_channel_best_effort());
        }

        /// Explicit cleanup. Stop is attempted and the StatusChanged token removed.
        pub fn cleanup(&mut self) -> Result<(), LifecycleError> {
            let mut first_err = None;
            // Try to stop if started/starting.
            let snap = self.state.snapshot();
            if matches!(snap.state, LifecycleState::Started | LifecycleState::Starting) {
                if let Err(e) = self.stop() {
                    first_err = Some(e);
                }
            }
            if let Some(token) = self.status_token.take() {
                if let Err(e) = self.publisher.RemoveStatusChanged(windows::Foundation::EventRegistrationToken { Value: token }) {
                    let err = winrt_err(LifecycleErrorKind::Cleanup, "remove_status_changed", e);
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
            if let Some(err) = first_err {
                Err(err)
            } else {
                Ok(())
            }
        }
    }

    impl Drop for WindowsLegacyApLifecycle {
        fn drop(&mut self) {
            let _ = self.cleanup();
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
        sm.begin_start().expect("start");
        sm.apply_publisher_status(PublisherStatus::Started);
        sm.set_observed_channel(ObservedChannel {
            channel: Some(6),
            frequency_mhz: Some(2437),
            band: Some("2.4GHz".to_string()),
            source: Some("test".to_string()),
            note: None,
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
        sm.begin_start().expect("start");
        sm.apply_publisher_status(PublisherStatus::Aborted);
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
        };
        assert!(channel.is_observed());
        // No config field for channel pinning exists; this is intentional.
        let cfg = LegacyApConfig::default();
        assert_eq!(cfg.adapter_id, None);
    }
}
