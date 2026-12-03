//! Wireless receiver bring-up probe, or live presentation with `--features desktop`. Requires an explicitly approved lab
//! radio configuration and a private, authenticated tunnel to the MFi backend.
use std::{error::Error, fs, io, net::SocketAddr, os::unix::fs::{MetadataExt, OpenOptionsExt}, path::PathBuf, sync::Arc, time::Duration};

use catplay_bt::{BluetoothBackend, PairingRequest, configured_backend, kernel_owner};

use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::{AirPlayReceiverSink, sink::AirPlayServerShared},
    msg::{Display, InfoMessageResponse},
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::{ScreenReceiverSink, ScreenReceiverSinkBox},
    video::EncodedVideoFrame,
};
use catplay_carplay_rx_gadget::{CarPlayWirelessGadget, CarPlayWirelessGadgetState, WirelessIdentityPaths};
use catplay_hap::HomekitStorageFile;
use catplay_mfi::{MfiDevice, server::MfiDeviceRemoteClient};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};

fn signer_address(value: &str) -> Result<SocketAddr, &'static str> {
    let addr: SocketAddr = value.parse().map_err(|_| "expected numeric loopback socket address")?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err("MFi endpoint must be a nonzero loopback socket; use a private tunnel");
    }
    Ok(addr)
}

// Optional lab-only local operator channel. The controller still enforces
// its 120-second window and 30-second per-request deadline.
struct LocalPairing {
    dir: PathBuf,
    opened: bool,
    sequence: u64,
    last: Option<PairingRequest>,
}

#[derive(Clone, Copy)]
enum ConsentKind<'a> {
    Numeric(u32),
    JustWorks(&'a str),
}

impl ConsentKind<'_> {
    fn request(self, sequence: u64) -> String {
        match self {
            Self::Numeric(code) => format!("{sequence} {code:06}"),
            Self::JustWorks(peer) => format!("just-works {sequence} {peer}"),
        }
    }

    fn response_matches(self, answer: &str, sequence: u64) -> bool {
        let expected = match self {
            Self::Numeric(code) => format!("accept {sequence} {code:06}"),
            Self::JustWorks(peer) => format!("accept-just-works {sequence} {peer}"),
        };
        answer.trim() == expected
    }
}

impl LocalPairing {
    fn new(dir: PathBuf) -> io::Result<Self> {
        let meta = fs::symlink_metadata(&dir)?;
        if !dir.is_absolute() || !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o777 != 0o700 || fs::read_dir(&dir)?.next().is_some() {
            return Err(io::Error::other("pairing directory must be fresh, absolute, root-owned and mode 0700"));
        }
        if configured_backend()? != BluetoothBackend::Kernel {
            return Err(io::Error::other("local pairing requires kernel Bluetooth backend"));
        }
        Ok(Self { dir, opened: false, sequence: 0, last: None })
    }

    fn clear(&self) {
        for name in ["request", "response", "request.tmp"] {
            let _ = fs::remove_file(self.dir.join(name));
        }
    }

    async fn tick(&mut self, adapter: &str) -> io::Result<()> {
        let Some(handle) = kernel_owner(adapter) else {
            self.clear();
            self.last = None;
            return Ok(());
        };
        if !self.opened {
            handle.open_pairing().await?;
            self.opened = true;
            eprintln!("PAIRING_WINDOW_OPEN");
        }
        let Some(req) = handle.pending_pairing() else {
            self.clear();
            self.last = None;
            return Ok(());
        };
        let kind = if req.is_just_works() {
            ConsentKind::JustWorks(&req.remote_mac)
        } else {
            ConsentKind::Numeric(req.passkey)
        };
        if !self.last.as_ref().is_some_and(|previous| previous.same_request(&req)) {
            self.clear();
            self.sequence += 1;
            let tmp = self.dir.join("request.tmp");
            use std::io::Write;
            let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            writeln!(file, "{}", kind.request(self.sequence))?;
            fs::rename(tmp, self.dir.join("request"))?;
            self.last = Some(req.clone());
            eprintln!("PAIRING_CONFIRMATION_PENDING");
        }
        match fs::read_to_string(self.dir.join("response")) {
            Ok(answer) => {
                fs::remove_file(self.dir.join("response"))?;
                let accept = kind.response_matches(&answer, self.sequence);
                let resolved = handle.resolve_pairing(&req, accept);
                self.clear();
                self.last = None;
                if resolved {
                    eprintln!("PAIRING_DECISION_ACCEPTED={accept}");
                } else {
                    eprintln!("PAIRING_REQUEST_EXPIRED");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

impl Drop for LocalPairing {
    fn drop(&mut self) { self.clear(); }
}

fn phase(state: &Result<CarPlayWirelessGadgetState, catplay_carplay_rx_gadget::CarPlayWirelessGadgetError>) -> &'static str {
    use CarPlayWirelessGadgetState::*;
    match state {
        Ok(Initial) => "initial",
        Ok(WaitingForBluetooth { .. }) => "waiting_bluetooth",
        Ok(StartingBluetooth { .. }) => "starting_bluetooth",
        Ok(StartingBluetoothPower { .. }) => "powering_bluetooth",
        Ok(WaitingForInterface { .. }) => "waiting_interface",
        Ok(WaitingForInterfaceRunning { .. }) => "waiting_interface_running",
        Ok(WaitingForStableMulticast { .. }) => "waiting_multicast",
        Ok(StartingServer { .. }) => "starting_server",
        Ok(StartingLastConnect { .. }) => "starting_last_connect",
        Ok(Inviting) => "inviting",
        Ok(Receiving) => "receiving",
        Ok(Passive) => "passive",
        Err(_) => "error",
    }
}

struct Probe;
impl AsyncShutdown for Probe {}
impl EventSleeper for Probe {}
impl EventReconciler for Probe {
    type Error = RtspError;
}
#[async_trait]
impl AirPlayReceiverSink for Probe {
    async fn on_info(&mut self, info: &mut InfoMessageResponse) {
        info.displays.push(Display {
            width_pixels: 800,
            height_pixels: 480,
            max_fps: Some(30),
            uuid: "eaa2a2f5-3d46-4e51-9d87-c78bf2d86a67".into(),
            ..Display::default()
        });
    }
    async fn open_screen(&mut self, _: Duration) -> RtspResult<ScreenReceiverSinkBox> {
        Ok(Box::new(FrameProbe(0)))
    }
}
struct FrameProbe(u64);
impl AsyncShutdown for FrameProbe {}
#[async_trait]
impl ScreenReceiverSink for FrameProbe {
    async fn init(&mut self) -> RtspResult<()> {
        eprintln!("screen stream opened");
        Ok(())
    }
    async fn process_frame(&mut self, frame: EncodedVideoFrame) -> RtspResult<()> {
        self.0 += 1;
        if self.0 == 1 || self.0 % 120 == 0 {
            eprintln!("frames={} dimensions={}x{}", self.0, frame.width, frame.height);
        }
        Ok(())
    }
}

fn parse_args(args: &[String]) -> Result<(String, String, String, String, Option<PathBuf>, bool), Box<dyn Error>> {
    if args.len() < 5 || args[0] != "--live" {
        return Err(
            "usage: wireless_headunit --live HCI IFACE SSID LOOPBACK_MFI_ADDR [--state-dir DIR] [--microphone]; set CATPLAY_LAB_WIFI_PASSWORD or use --state-dir".into(),
        );
    }
    let mut state_dir = std::env::var_os("CATPLAY_RECEIVER_STATE_DIR").map(PathBuf::from);
    let mut microphone = false;
    let mut i = 5;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                i += 1;
                let dir = args.get(i).ok_or("--state-dir requires a value")?;
                state_dir = Some(PathBuf::from(dir));
            }
            "--microphone" => {
                if !cfg!(feature = "desktop-mic") {
                    return Err("--microphone requires a build with the desktop-mic feature".into());
                }
                microphone = true;
            }
            unknown => return Err(format!("unknown argument: {unknown}").into()),
        }
        i += 1;
    }
    Ok((args[1].clone(), args[2].clone(), args[3].clone(), args[4].clone(), state_dir, microphone))
}

fn resolve_password(state_dir: Option<&PathBuf>) -> Result<String, Box<dyn Error>> {
    if let Ok(password) = std::env::var("CATPLAY_LAB_WIFI_PASSWORD") {
        if !(8..=63).contains(&password.len()) {
            return Err("expected WPA passphrase of 8-63 bytes".into());
        }
        if let Some(dir) = state_dir {
            // Opt-in persistence: keep the explicit lab password stable across restarts.
            WirelessIdentityPaths::new(dir).save_wifi_passphrase(&password)?;
        }
        return Ok(password);
    }
    let dir = state_dir.ok_or("set CATPLAY_LAB_WIFI_PASSWORD or pass --state-dir for opt-in persistence")?;
    Ok(WirelessIdentityPaths::new(dir).load_or_create_wifi_passphrase()?)
}

fn main() -> Result<(), Box<dyn Error>> {
    // Dispatch before reading pairing state, credentials, or opening radios.
    #[cfg(feature = "desktop")]
    if let Some(code) = catplay_desktop::audio_session::maybe_dispatch_audio_helper_from_env() {
        std::process::exit(code);
    }
    #[cfg(feature = "desktop")]
    catplay_desktop::bootstrap::install_shutdown_handlers()?;
    let result = run();
    #[cfg(feature = "desktop")]
    catplay_desktop::bootstrap::mark_shutdown_complete();
    result
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (hci, iface, ssid, mfi_addr, state_dir, microphone) = parse_args(&args)?;
    let addr = signer_address(&mfi_addr)?;
    let password = resolve_password(state_dir.as_ref())?;
    let state = state_dir.as_ref().map(WirelessIdentityPaths::new);
    let homekit = match &state {
        Some(paths) => {
            paths.ensure_private_dir()?;
            let db = paths.homekit_db();
            HomekitStorageFile::file(db.to_str().ok_or("state dir is not valid UTF-8")?)?
        }
        None => HomekitStorageFile::memory(),
    };
    let bt_cache = state.as_ref().map(|p| p.bt_last_connect().to_string_lossy().into_owned());
    let mut pairing = std::env::var_os("CATPLAY_LAB_PAIRING_DIR").map(|p| LocalPairing::new(p.into())).transpose()?;

    let mfi = Arc::new(MfiDeviceRemoteClient::new(addr.to_string())?);
    if mfi.read_certificate()?.is_empty() {
        return Err("MFi backend returned empty certificate".into());
    }
    eprintln!("MFi certificate available (not logged)");
    #[cfg(not(feature = "desktop"))]
    let _ = microphone;
    #[cfg(not(feature = "desktop"))]
    return tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut receiver = CarPlayWirelessGadget::new(
            homekit, Some(mfi), AirPlayServerShared::new(),
            "CatPlay Laptop Lab", &hci, &iface, &ssid, Some(&password),
            true, None, bt_cache.as_deref(), || Probe,
        );
        let stop = tokio::signal::ctrl_c();
        tokio::pin!(stop);
        let mut previous = None;
        loop {
            let _ = receiver.reconcile().await;
            if previous.as_ref() != Some(receiver.state()) {
                eprintln!("RECEIVER_PHASE={}", phase(receiver.state()));
                previous = Some(receiver.state().clone());
            }
            if let Some(local) = pairing.as_mut() {
                if let Err(e) = local.tick(&hci).await {
                    receiver.shutdown().await;
                    return Err(e.into());
                }
            }
            tokio::select! {
                result = &mut stop => {
                    receiver.shutdown().await;
                    result?;
                    return Ok::<(), Box<dyn Error>>(());
                }
                _ = receiver.sleep() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    });

    #[cfg(feature = "desktop")]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        use catplay_desktop::{bootstrap, presentation::run_source_with_ui_shutdown,
            settings::{self, DesktopSettings}, ui::{SettingsPanel, UiAction},
            worker::{spawn_supervised_worker, DEFAULT_WORKER_JOIN_TIMEOUT}};
        use catplay_desktop_receiver::Desktop;

        let shutdown = bootstrap::shutdown_flag();
        let config = settings::default_settings_path();
        let initial = match &config {
            Some(path) => settings::load_settings_or_default(path)?,
            None => DesktopSettings::default(),
        };
        let desktop = Arc::new(Desktop::from_launch_settings(&initial, microphone)?);
        let automatic = Arc::new(AtomicBool::new(initial.auto_reconnect));
        let worker_automatic = automatic.clone();
        let mut panel = SettingsPanel::new(initial);
        let reconnect = Arc::new(AtomicBool::new(false));
        let worker_reconnect = reconnect.clone();
        let worker_shutdown = shutdown.clone();
        let sink_desktop = desktop.clone();
        let worker = spawn_supervised_worker("catplay-linux-receiver", shutdown.clone(), move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async move {
                let make_receiver = || {
                    let sink_desktop = sink_desktop.clone();
                    CarPlayWirelessGadget::new(homekit.clone(), Some(mfi.clone()), AirPlayServerShared::new(),
                        "CatPlay Laptop Lab", &hci, &iface, &ssid, Some(&password), true, None, bt_cache.as_deref(),
                        move || sink_desktop.sink())
                };
                let mut receiver = make_receiver();
                let mut policy = settings::ReconnectPolicy::default();
                let mut last_blocked = None;
                let mut previous = None;
                while !worker_shutdown.load(Ordering::Acquire) {
                    if worker_reconnect.swap(false, Ordering::AcqRel) {
                        policy.request(std::time::Instant::now());
                        last_blocked = None;
                        receiver.shutdown().await;
                        if worker_shutdown.load(Ordering::Acquire) { break; }
                        // Preserve consent policy: reconnect must not open a
                        // new pairing window or accept a stale local response.
                        if let Some(local) = pairing.as_mut() { local.clear(); local.last = None; }
                        receiver = make_receiver();
                        previous = None;
                    }
                    let blocked = policy.invites_blocked(
                        worker_automatic.load(Ordering::Acquire),
                        phase(receiver.state()) == "receiving",
                        std::time::Instant::now(),
                    );
                    if last_blocked != Some(blocked) {
                        receiver.child_mut().set_invites_blocked(blocked);
                        last_blocked = Some(blocked);
                    }
                    let _ = receiver.reconcile().await;
                    if previous.as_ref() != Some(receiver.state()) {
                        eprintln!("RECEIVER_PHASE={}", phase(receiver.state()));
                        previous = Some(receiver.state().clone());
                    }
                    if let Some(local) = pairing.as_mut() {
                        if let Err(e) = local.tick(&hci).await {
                            receiver.shutdown().await;
                            return Err(e.to_string());
                        }
                    }
                    tokio::select! {
                        _ = receiver.sleep() => {},
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {},
                    }
                }
                receiver.shutdown().await;
                Ok(())
            })
        })?;
        let mut on_action = |action: UiAction, settings: &DesktopSettings| {
            automatic.store(settings.auto_reconnect, Ordering::Release);
            let needs_reconnect = desktop.apply_desktop_settings(settings);
            let input_changed = desktop.set_microphone_device(settings.microphone_device.as_deref());
            match action {
                UiAction::MicrophoneRequested(enabled) => {
                    match desktop.set_microphone_enabled(enabled) {
                        Ok(()) => Some(if enabled {
                            "Microphone enabled; request reconnect to advertise input".into()
                        } else {
                            "Microphone disabled; request reconnect to withdraw input".into()
                        }),
                        Err(e) => Some(e.into()),
                    }
                }
                UiAction::ReconnectRequested => {
                    reconnect.store(true, Ordering::Release);
                    Some("Restart requested; waiting for active session confirmation".into())
                }
                UiAction::SettingsChanged if input_changed => Some("Input endpoint changed; select Request reconnect to apply".into()),
                UiAction::SettingsChanged if needs_reconnect => Some("Display staged; select Request reconnect to apply".into()),
                UiAction::SettingsChanged => Some("Settings updated; save to persist".into()),
                _ => None,
            }
        };
        let result = run_source_with_ui_shutdown(desktop.clone(), "CatPlay Laptop Lab (F1 settings, Esc exits)",
            true, None, Some(&mut panel), config.as_deref(), Some(shutdown.clone()), Some(&mut on_action));
        shutdown.store(true, Ordering::Release);
        worker.join_bounded(DEFAULT_WORKER_JOIN_TIMEOUT).into_result().map_err(|e| -> Box<dyn Error> { e.into() })?;
        let stats = result?;
        eprintln!("Presentation exited: {} frames, {} native buffer submissions", stats.frames, stats.submissions);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_comparison_requires_current_sequence_and_exact_code() {
        let kind = ConsentKind::Numeric(12345);
        assert_eq!(kind.request(3), "3 012345");
        assert!(kind.response_matches("accept 3 012345\n", 3));
        for answer in ["accept 2 012345", "accept 3 12345", "accept 3 012346", "yes", "reject 3 012345"] {
            assert!(!kind.response_matches(answer, 3));
        }
    }
    #[test]
    fn just_works_requires_explicit_consent_bound_to_sequence_and_peer() {
        let kind = ConsentKind::JustWorks("02:00:00:00:00:01");
        assert_eq!(kind.request(7), "just-works 7 02:00:00:00:00:01");
        assert!(kind.response_matches("accept-just-works 7 02:00:00:00:00:01\n", 7));
        for answer in [
            "accept-just-works 6 02:00:00:00:00:01",
            "accept-just-works 7 02:00:00:00:00:02",
            "accept 7 000000",
            "pair",
            "reject",
        ] {
            assert!(!kind.response_matches(answer, 7));
        }
        assert!(!ConsentKind::Numeric(0).response_matches("accept-just-works 7 02:00:00:00:00:01", 7));
    }

    #[test]
    fn signer_must_be_private_loopback() {
        assert!(signer_address("127.0.0.1:9000").is_ok());
        assert!(signer_address("[::1]:9000").is_ok());
        for bad in ["0.0.0.0:9000", "192.168.1.1:9000", "127.0.0.1:0", "localhost:9000"] {
            assert!(signer_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn microphone_flag_requires_capture_feature() {
        let args = ["--live", "hci0", "wlan0", "ssid", "127.0.0.1:19002", "--microphone"]
            .into_iter().map(str::to_string).collect::<Vec<_>>();
        if cfg!(feature = "desktop-mic") { assert!(parse_args(&args).unwrap().5); }
        else { assert!(parse_args(&args).is_err()); }
    }

    #[test]
    fn parse_args_accepts_optional_state_dir() {
        let args = ["--live", "hci0", "wlan0", "ssid", "127.0.0.1:19002", "--state-dir", "/tmp/state"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let (_, _, _, _, state, microphone) = parse_args(&args).unwrap();
        assert!(!microphone);
        assert_eq!(state, Some(PathBuf::from("/tmp/state")));
    }
}
