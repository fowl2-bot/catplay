//! Minimal Windows wireless CarPlay receiver with live desktop projection.
//!
//! Wires catplay_desktop_receiver::Desktop as the AirPlay sink/presentation
//! source, runs the presentation loop on the UI thread, and reconciles the
//! CarPlay wireless gadget on an owned worker thread. No live radio/device
//! validation is performed by this code itself; operator controls runtime.

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use catplay_carplay_rx_gadget::{CarPlayWirelessGadget, CarPlayWirelessGadgetState, WirelessIdentityPaths};
use catplay_desktop::bootstrap;
use catplay_desktop::presentation::run_source_with_ui_shutdown;
use catplay_desktop::settings::{self, DesktopSettings};
use catplay_desktop::ui::{SettingsPanel, UiAction};
use catplay_desktop::worker::{DEFAULT_WORKER_JOIN_TIMEOUT, spawn_supervised_worker};
use catplay_desktop_receiver::Desktop;
use catplay_hap::HomekitStorageFile;
use catplay_mfi::{MfiDevice, server::MfiDeviceRemoteClient};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};

fn signer_address(value: &str) -> Result<SocketAddr, Box<dyn Error>> {
    let addr: SocketAddr = value
        .parse()
        .map_err(|_| "expected numeric loopback socket address")?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err("MFi endpoint must be a nonzero loopback socket; use a private tunnel".into());
    }
    Ok(addr)
}

fn parse_args(args: &[String]) -> Result<(String, String, String, String, Option<PathBuf>, bool), Box<dyn Error>> {
    if args.len() < 5 || args[0] != "--live" {
        return Err(
            "usage: catplay-windows-receiver --live BT_ADAPTER IFACE SSID LOOPBACK_MFI_ADDR [--state-dir DIR] [--microphone]\n\
             BT_ADAPTER: Windows Bluetooth adapter identifier/name accepted by catplay_bt.\n\
             IFACE: explicit preconfigured Wi-Fi/network interface name.\n\
             LOOPBACK_MFI_ADDR: numeric loopback signer endpoint, e.g. 127.0.0.1:19002.\n\
             CATPLAY_LAB_WIFI_PASSWORD or --state-dir required for Wi-Fi passphrase."
                .into(),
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
            WirelessIdentityPaths::new(dir).save_wifi_passphrase(&password)?;
        }
        return Ok(password);
    }
    let dir = state_dir.ok_or("set CATPLAY_LAB_WIFI_PASSWORD or pass --state-dir for opt-in persistence")?;
    Ok(WirelessIdentityPaths::new(dir).load_or_create_wifi_passphrase()?)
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

fn report_error(err: &dyn Error) {
    eprintln!("catplay-windows-receiver: {err}");
    let mut source = err.source();
    while let Some(cause) = source {
        eprintln!("  caused by: {cause}");
        source = cause.source();
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    bootstrap::install_shutdown_handlers().map_err(|e| -> Box<dyn Error> { format!("install shutdown handlers: {e}").into() })?;
    let shutdown = bootstrap::shutdown_flag();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let (bt_adapter, iface, ssid, mfi_addr, state_dir, microphone) = parse_args(&args)?;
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
    let bt_cache = state
        .as_ref()
        .map(|p| p.bt_last_connect().to_string_lossy().into_owned());

    let mfi = Arc::new(MfiDeviceRemoteClient::new(addr.to_string())?);
    if mfi.read_certificate()?.is_empty() {
        return Err("MFi backend returned empty certificate".into());
    }
    eprintln!("MFi certificate available (not logged)");

    let config_path = settings::default_settings_path();
    let initial = match &config_path {
        Some(path) => settings::load_settings_or_default(path)?,
        None => DesktopSettings::default(),
    };
    let desktop = Arc::new(Desktop::from_launch_settings(&initial, microphone)?);
    let mut panel = SettingsPanel::new(initial);
    let reconnect = Arc::new(AtomicBool::new(false));
    let worker_reconnect = reconnect.clone();
    let sink_desktop = desktop.clone();
    // Shared flag (same underlying Arc as `shutdown`): used by the worker
    // loop and set by supervision on every worker exit.
    let worker_shutdown = shutdown.clone();

    // Supervised worker: orderly shutdown is signaled on ALL exits (startup
    // error incl. runtime construction, error, panic unwind, normal); the
    // shared `shutdown` flag drives `run_source_with_shutdown`, so the UI
    // exits promptly rather than waiting for operator window close. Worker
    // error is propagated, not just observed after UI returns.
    let worker = match spawn_supervised_worker("catplay-receiver-worker", shutdown.clone(), move || -> Result<(), String> {
        // Worker runtime construction can fail; if it does, supervision
        // still signals shutdown on this early exit.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async move {
            // Recreate the transport only after the previous instance has
            // completed shutdown. Keep the same pairing identity and cache.
            let make_receiver = || {
                let sink_desktop = sink_desktop.clone();
                CarPlayWirelessGadget::new(
                homekit.clone(),
                Some(mfi.clone()),
                AirPlayServerShared::new(),
                "CatPlay Windows Lab",
                &bt_adapter,
                &iface,
                &ssid,
                Some(&password),
                true,
                None,
                bt_cache.as_deref(),
                move || sink_desktop.sink(),
                )
            };
            let mut receiver = make_receiver();
            let mut previous = None;
            while !worker_shutdown.load(Ordering::Acquire) {
                if worker_reconnect.swap(false, Ordering::AcqRel) {
                    receiver.shutdown().await;
                    if worker_shutdown.load(Ordering::Acquire) { break; }
                    receiver = make_receiver();
                    previous = None;
                }
                let _ = receiver.reconcile().await;
                if previous.as_ref() != Some(receiver.state()) {
                    eprintln!("RECEIVER_PHASE={}", phase(receiver.state()));
                    previous = Some(receiver.state().clone());
                }
                tokio::select! {
                    _ = receiver.sleep() => {}
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
            receiver.shutdown().await;
            Ok::<(), String>(())
        })
    }) {
        Ok(worker) => worker,
        Err(e) => {
            // No worker will run; still request orderly shutdown.
            shutdown.store(true, Ordering::Release);
            bootstrap::mark_shutdown_complete();
            return Err(format!("spawn receiver worker: {e}").into());
        }
    };

    let mut on_action = |action: UiAction, settings: &DesktopSettings| {
        let needs_reconnect = desktop.apply_desktop_settings(settings);
        match action {
            UiAction::ReconnectRequested => {
                reconnect.store(true, Ordering::Release);
                Some("Restart requested; waiting for active session confirmation".into())
            }
            UiAction::SettingsChanged if needs_reconnect => Some("Display staged; select Request reconnect to apply".into()),
            UiAction::SettingsChanged => Some("Settings updated; save to persist".into()),
            _ => None,
        }
    };
    let present_result = run_source_with_ui_shutdown(
        desktop.clone(),
        "CatPlay Windows Receiver (F1 settings, Esc exits)",
        true,
        None,
        Some(&mut panel),
        config_path.as_deref(),
        Some(shutdown.clone()),
        Some(&mut on_action),
    );

    // Request shutdown and wait BOUNDED for actual worker termination.
    // Never an unbounded `join()`. On timeout the worker is not killed and
    // shutdown remains requested; the timeout is surfaced as an error.
    //
    // This bound is on actual worker termination and is distinct from the
    // five-second OS shutdown-handler wait
    // (`bootstrap::wait_for_shutdown_complete(5s)`, Windows
    // CTRL_CLOSE/LOGOFF/SHUTDOWN), which only bounds waiting for
    // `bootstrap::mark_shutdown_complete`, not worker reconcile/shutdown.
    shutdown.store(true, Ordering::Release);
    let worker_result = worker
        .join_bounded(DEFAULT_WORKER_JOIN_TIMEOUT)
        .into_result();
    shutdown.store(true, Ordering::Release);

    bootstrap::mark_shutdown_complete();

    match present_result {
        Ok(stats) => {
            println!(
                "Presentation exited: {} frames, {} native buffer submissions",
                stats.frames, stats.submissions
            );
            eprintln!("{}", bootstrap::shutdown_message(shutdown.load(Ordering::Acquire)));
            // Propagate worker failure first (orderly worker supervision).
            if let Err(e) = worker_result {
                return Err(e.into());
            }
            Ok(())
        }
        Err(present_err) => {
            eprintln!("{}", bootstrap::shutdown_message(shutdown.load(Ordering::Acquire)));
            // Propagate worker failure first; then presentation error.
            if let Err(e) = worker_result {
                return Err(e.into());
            }
            Err(present_err)
        }
    }
}

fn main() {
    let result = run();
    bootstrap::mark_shutdown_complete();
    if let Err(err) = result {
        report_error(err.as_ref());
        std::process::exit(1);
    }
}
