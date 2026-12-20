// Minimal Windows wireless CarPlay receiver with live desktop projection.
//
// Wires catplay_desktop_receiver::Desktop as the AirPlay sink/presentation
// source, runs the presentation loop on the UI thread, and reconciles the
// CarPlay wireless gadget on an owned worker thread. No live radio/device
// validation is performed by this code itself; operator controls runtime.
//
// Shared implementation for the GUI binary (main.rs) and the optional
// console-subsystem CLI companion (main_cli.rs). The wrappers own the crate
// attributes, including the Windows subsystem choice.

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use catplay_carplay_rx_gadget::{CarPlayWirelessGadget, CarPlayWirelessGadgetState, WirelessIdentityPaths};
use catplay_desktop::bootstrap;
use catplay_desktop::presentation::run_source_with_ui_shutdown;
use catplay_desktop::settings::{self, DesktopSettings};
use catplay_desktop::ui::{SettingsPanel, UiAction};
use catplay_desktop::worker::{DEFAULT_WORKER_JOIN_TIMEOUT, spawn_supervised_worker};
use catplay_desktop_receiver::Desktop;
use catplay_hap::HomekitStorageFile;
use catplay_mfi::{MfiDeficeRef, MfiDeviceLocal, server::MfiDeviceRemoteClient};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};

mod lan;
mod wifi_direct;
mod diagnostic_log;
mod log_server;
mod control;
mod launcher;
#[cfg_attr(not(windows), allow(dead_code))]
mod listener_readiness;
mod phone_profiles;
mod pair_retry;
#[cfg_attr(not(windows), allow(dead_code))]
mod fallback;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod wlan_profile;
#[cfg(any(windows,test))]
mod setup_readiness;
#[cfg(any(windows,test))]
mod setup;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetworkMode {
    Hotspot,
    ExistingLan,
    WifiDirect,
}

fn signer_address(value: &str) -> Result<SocketAddr, Box<dyn Error>> {
    let addr: SocketAddr = value
        .parse()
        .map_err(|_| "expected numeric loopback socket address")?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err("MFi endpoint must be a nonzero loopback socket; use a private tunnel".into());
    }
    Ok(addr)
}

#[derive(Debug, PartialEq, Eq)]
enum Signer {
    Remote(SocketAddr),
    LocalDir(PathBuf),
}

fn parse_signer(args: &[String]) -> Result<(Signer, usize), Box<dyn Error>> {
    match args.first().map(String::as_str) {
        Some("--local-mfi-dir") => {
            let dir = args.get(1).filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or("--local-mfi-dir requires a directory")?;
            Ok((Signer::LocalDir(PathBuf::from(dir)), 2))
        }
        Some(addr) => Ok((Signer::Remote(signer_address(addr)?), 1)),
        None => Err("specify a loopback MFi address or --local-mfi-dir DIR".into()),
    }
}

fn open_signer(signer: &Signer) -> Result<MfiDeficeRef, Box<dyn Error>> {
    match signer {
        Signer::Remote(addr) => Ok(Arc::new(MfiDeviceRemoteClient::new(addr.to_string())?)),
        Signer::LocalDir(dir) => {
            let certificate = std::fs::read(dir.join("certificate.p7b"))
                .map_err(|e| format!("read local MFi certificate: {e}"))?;
            let identity = std::fs::read(dir.join("identity.pk8"))
                .map_err(|e| format!("read local MFi identity: {e}"))?;
            Ok(Arc::new(MfiDeviceLocal::new(&certificate, &identity)?))
        }
    }
}

fn parse_args(args: &[String]) -> Result<(String, String, String, Signer, Option<PathBuf>, bool, NetworkMode, bool, lan::PeerOptions), Box<dyn Error>> {
    if args.len() < 5 || args[0] != "--live" {
        return Err(
            "usage: catplay-windows-receiver --live BT_ADAPTER IFACE SSID (LOOPBACK_MFI_ADDR | --local-mfi-dir DIR) [--state-dir DIR] [--microphone] [--existing-lan | --wifi-direct] [--multitouch] [--choose-phone | --forget-phone | --phone NAME] [--profile-name NAME] [--all-paired-peers] [--gui-phone-picker] [--no-file-log]\n\
             BT_ADAPTER: Windows Bluetooth adapter identifier/name accepted by catplay_bt.\n\
             IFACE: explicit preconfigured Wi-Fi/network interface name.\n\
             LOOPBACK_MFI_ADDR: numeric loopback signer endpoint, e.g. 127.0.0.1:19002.\n\
             --local-mfi-dir DIR: read authorised certificate.p7b and identity.pk8 locally; no listener.\n\
             --existing-lan: select a paired Bluetooth device by name; use an already-connected WLAN; explicit CATPLAY_LAN_WIFI_PASSWORD required (never persisted).\n\
             --wifi-direct: start a managed experimental Windows Wi-Fi Direct AP; IFACE=auto or explicit virtual adapter. Otherwise CATPLAY_LAB_WIFI_PASSWORD or --state-dir required for hotspot passphrase."
                .into(),
        );
    }
    let mut state_dir = std::env::var_os("CATPLAY_RECEIVER_STATE_DIR").map(PathBuf::from);
    let mut microphone = false;
    let mut network_mode = NetworkMode::Hotspot;
    let mut multitouch = false;
    let mut peer_options = lan::PeerOptions::default();
    let (signer, consumed) = parse_signer(&args[4..])?;
    let mut i = 4 + consumed;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                i += 1;
                let dir = args.get(i).ok_or("--state-dir requires a value")?;
                state_dir = Some(PathBuf::from(dir));
            }
            "--existing-lan" if network_mode == NetworkMode::Hotspot => network_mode = NetworkMode::ExistingLan,
            "--wifi-direct" if network_mode == NetworkMode::Hotspot => network_mode = NetworkMode::WifiDirect,
            "--choose-phone" if !peer_options.choose && !peer_options.forget => peer_options.choose = true,
            "--forget-phone" if !peer_options.choose && !peer_options.forget => peer_options.forget = true,
            "--phone" => {
                if peer_options.select_profile.is_some() {
                    return Err("duplicate --phone".into());
                }
                i += 1;
                let name = args.get(i).ok_or("--phone requires a profile name")?;
                peer_options.select_profile = Some(phone_profiles::validate_profile_name(name)?);
            }
            "--profile-name" => {
                if peer_options.profile_name.is_some() {
                    return Err("duplicate --profile-name".into());
                }
                i += 1;
                let name = args.get(i).ok_or("--profile-name requires a name")?;
                peer_options.profile_name = Some(phone_profiles::validate_profile_name(name)?);
            }
            "--all-paired-peers" => peer_options.all_paired = true,
            "--gui-phone-picker" => peer_options.graphical = true,
            "--microphone" => {
                if !cfg!(feature = "desktop-mic") {
                    return Err("--microphone requires a build with the desktop-mic feature".into());
                }
                microphone = true;
            }
            "--multitouch" => multitouch = true,
            unknown => return Err(format!("unknown argument: {unknown}").into()),
        }
        i += 1;
    }
    if peer_options.select_profile.is_some()
        && (peer_options.choose
            || peer_options.forget
            || peer_options.all_paired
            || peer_options.profile_name.is_some())
    {
        return Err(
            "--phone cannot be combined with --choose-phone, --forget-phone, --all-paired-peers, or --profile-name"
                .into(),
        );
    }
    if peer_options.all_paired && !peer_options.forget { peer_options.choose = true; }
    if network_mode != NetworkMode::ExistingLan && peer_options != lan::PeerOptions::default() {
        return Err("Phone selection options require --existing-lan".into());
    }
    if (peer_options.forget
        || peer_options.select_profile.is_some()
        || peer_options.profile_name.is_some())
        && state_dir.is_none()
    {
        return Err("--forget-phone, --phone, and --profile-name require --state-dir".into());
    }
    if network_mode == NetworkMode::WifiDirect && (args[2].trim().is_empty() || args[3].is_empty() || args[3].len() > 32) {
        return Err("Wi-Fi Direct requires IFACE (or auto) and a 1-32 byte SSID".into());
    }
    Ok((args[1].clone(), args[2].clone(), args[3].clone(), signer, state_dir, microphone, network_mode, multitouch, peer_options))
}

fn resolve_password(state_dir: Option<&PathBuf>) -> Result<String, Box<dyn Error>> {
    if let Ok(password) = std::env::var("CATPLAY_LAB_WIFI_PASSWORD") {
        if !wifi_direct::valid_wpa_passphrase(&password) {
            return Err("expected WPA passphrase of 8-63 printable ASCII bytes".into());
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

fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    bootstrap::install_shutdown_handlers().map_err(|e| -> Box<dyn Error> { format!("install shutdown handlers: {e}").into() })?;
    let shutdown = bootstrap::shutdown_flag();
    let reconnect = Arc::new(AtomicBool::new(false));
    control::start(shutdown.clone(),reconnect.clone())?;

    let (bt_adapter, iface, ssid, signer, state_dir, microphone, network_mode, multitouch, peer_options) = parse_args(args)?;
    if network_mode == NetworkMode::WifiDirect && !cfg!(windows) {
        return Err("Wi-Fi Direct AP is supported only on Windows".into());
    }
    // Validate credentials before creating persistent identity or starting radio work.
    let mfi = open_signer(&signer)?;
    if mfi.read_certificate()?.is_empty() {
        return Err("MFi backend returned empty certificate".into());
    }
    eprintln!("MFi certificate available (not logged)");
    let lan_snapshot = match network_mode {
        NetworkMode::ExistingLan => {
            let snapshot = lan::snapshot(&iface, &ssid)?;
            eprintln!("Existing LAN preflight passed; no network configuration changes");
            Some(snapshot)
        }
        NetworkMode::Hotspot | NetworkMode::WifiDirect => None,
    };
    let default_config_path = settings::default_settings_path();
    let state = state_dir.as_ref().map(WirelessIdentityPaths::new);
    let (pinned_profile, config_path, initial) = match network_mode {
        NetworkMode::ExistingLan => {
            let resolved = lan::pick_paired_profile(
                state.as_ref(),
                &peer_options,
            )?;
            let expected_peer = match std::env::var(control::EXPECTED_PEER) {
                Ok(value) => Some(value),
                Err(std::env::VarError::NotPresent) => None,
                Err(_) => return Err("Invalid switch identity pin".into()),
            };
            control::validate_expected_peer(expected_peer.as_deref(), resolved.peer_address)?;
            match std::env::var(control::EXPECTED_PROFILE_ID) {
                Ok(id) if id != resolved.profile_id => return Err("Selected saved phone profile changed".into()),
                Err(std::env::VarError::NotUnicode(_)) => return Err("Invalid expected phone profile".into()),
                _ => {}
            }
            eprintln!("Active phone profile: {}", resolved.profile_name);
            (Some(resolved.clone()), resolved.settings_path, resolved.settings)
        }
        NetworkMode::Hotspot | NetworkMode::WifiDirect => {
            let initial = match &default_config_path {
                Some(path) => settings::load_settings_or_default(path)?,
                None => DesktopSettings::default(),
            };
            (None, default_config_path, initial)
        }
    };
    if shutdown.load(Ordering::Acquire) { return Ok(()); }
    let password = match network_mode {
        NetworkMode::ExistingLan => lan::validate_password(
            std::env::var("CATPLAY_LAN_WIFI_PASSWORD").ok()
        )?,
        NetworkMode::Hotspot | NetworkMode::WifiDirect => resolve_password(state_dir.as_ref())
            .map_err(|e| format!("Resolve persisted hotspot passphrase: {e}"))?,
    };

    let homekit = match &state {
        Some(paths) => {
            paths.ensure_private_dir()?;
            let db = paths.homekit_db();
            HomekitStorageFile::file(db.to_str().ok_or("state dir is not valid UTF-8")?)?
        }
        None => HomekitStorageFile::memory(),
    };
    let bt_cache = match network_mode {
        NetworkMode::ExistingLan => None,
        NetworkMode::Hotspot | NetworkMode::WifiDirect => state.as_ref().map(|p| p.bt_last_connect().to_string_lossy().into_owned()),
    };

    catplay_desktop::diagnostics::set_level(initial.log_level);
    eprintln!("Logging preset: {}",catplay_desktop::diagnostics::level().label());
    let desktop = Arc::new(Desktop::from_launch_settings(&initial, microphone)?);
    desktop.request_multitouch(multitouch);
    let automatic = Arc::new(AtomicBool::new(initial.auto_reconnect));
    let worker_automatic = automatic.clone();
    let mut panel = SettingsPanel::new(initial);
    panel.set_control_window_available(std::env::var(control::ENABLED).as_deref()==Ok("1"));
    // Only the setup supervisor may enable a startup handoff, and the
    // current pinned peer must still be in the opted-in preference order.
    let fallback_enabled = if std::env::var(control::ENABLED).as_deref()==Ok("1")
        && std::env::var(control::FALLBACK_ENABLED).as_deref()==Ok("1")
        && std::env::var(control::EXPECTED_PROFILE_ID).is_ok()
        && std::env::var(control::EXPECTED_PEER).is_ok()
    {
        if let (Some(paths), Some(profile))=(&state,&pinned_profile) {
            let order=phone_profiles::automatic_fallback_order(paths,&lan::PeerOptions::default())?;
            let peer=fallback::Candidate {id:profile.profile_id.clone(),name:profile.profile_name.clone(),address:profile.peer_address};
            fallback::Plan::new(order,&peer).is_some()
        } else { false }
    } else { false };
    let handoff = Arc::new(AtomicBool::new(false));
    let worker_handoff=handoff.clone();
    let fallback_cancelled=Arc::new(AtomicBool::new(false));
    let worker_fallback_cancelled=fallback_cancelled.clone();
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
            let mut ap = if network_mode == NetworkMode::WifiDirect {
                Some(wifi_direct::ApSession::start(&iface, &ssid, &password, &worker_shutdown).await?)
            } else { None };
            let bound_iface = if let Some(ap) = &ap {
                ap.interface().to_owned()
            } else {
                lan_snapshot.as_ref().map_or_else(|| iface.clone(), |lan| lan.adapter_id().to_owned())
            };
            let verify_pinned = || -> Result<(), phone_profiles::PinnedPeerError> {
                if let Some(profile) = &pinned_profile {
                    phone_profiles::revalidate_pinned_peer(state.as_ref(), profile, lan::verify_pinned_address)?;
                }
                Ok(())
            };
            // Keep the startup admission latch across same-peer transport
            // recreation (LAN recovery, for example).
            let startup_shared=AirPlayServerShared::new();
            let make_receiver = || {
                let sink_desktop = sink_desktop.clone();
                let mut gadget = CarPlayWirelessGadget::new(
                homekit.clone(),
                Some(mfi.clone()),
                if fallback_enabled { startup_shared.clone() } else { AirPlayServerShared::new() },
                "CatPlay Windows Lab",
                &bt_adapter,
                &bound_iface,
                &ssid,
                Some(&password),
                true,
                None,
                bt_cache.as_deref(),
                move || sink_desktop.sink(),
                );
                #[cfg(windows)]
                if let Some(profile) = &pinned_profile {
                    gadget.child_mut().set_allowed_peer(profile.mac);
                }
                gadget
            };
            let mut receiver: Option<catplay_util::Reconciler<CarPlayWirelessGadget<catplay_desktop_receiver::Receiver>>> = None;
            let mut pair_retry = pair_retry::PairRetry::default();
            let mut policy = settings::ReconnectPolicy::default();
            let mut last_blocked = None;
            let mut previous = None;
            let mut projection_active = false;
            let mut last_advertisement_report: Option<(control::Advertisement, Instant)> = None;
            let mut last_error: Option<(String, Instant)> = None;
            let mut last_lan_check = Instant::now();
            let mut last_iteration = last_lan_check;
            let mut last_pair_check = last_lan_check;
            let mut was_receiving = false;
            let mut recovery = lan_snapshot.map(lan::Recovery::new);
            let mut lan_failure = None;
            let mut last_ap_check = Instant::now();
            let mut waiting_since: Option<Instant> = None;
            let mut manual_pending = false;
            while !worker_shutdown.load(Ordering::Acquire) {
                let now = Instant::now();
                if let Some(ap) = ap.as_mut() {
                    if now.duration_since(last_ap_check) >= Duration::from_millis(200) {
                        last_ap_check = now;
                        if let Err(e) = ap.check() {
                            lan_failure = Some(e);
                            break;
                        }
                    }
                }
                let new_reconnect = worker_reconnect.swap(false, Ordering::AcqRel);
                if new_reconnect { worker_fallback_cancelled.store(true,Ordering::Release); }
                manual_pending |= new_reconnect;
                if waiting_since.is_some_and(|since| now.duration_since(since) >= Duration::from_secs(120)) {
                    lan_failure = Some("Configured WLAN did not stabilize within two minutes; check Wi-Fi and start again".into());
                    break;
                }
                // A long scheduling gap includes suspend/resume. Revalidate
                // even if the surviving interface reports the same addresses.
                let interrupted = now.duration_since(last_iteration) >= Duration::from_secs(8);
                last_iteration = now;
                if let Some(recovery) = &mut recovery {
                    if interrupted || now.duration_since(last_lan_check) >= Duration::from_secs(2) {
                        last_lan_check = now;
                        match recovery.observe(lan::snapshot(&iface, &ssid).ok(), interrupted) {
                            lan::RecoveryAction::Keep => {}
                            lan::RecoveryAction::Wait => {
                                if waiting_since.is_none() {
                                    waiting_since = Some(now);
                                    eprintln!("RECEIVER_PHASE=waiting_trusted_lan");
                                }
                                if let Some(mut active) = receiver.take() {
                                    projection_active = false;
                                    active.shutdown().await;
                                    last_iteration = Instant::now();
                                    last_lan_check = last_iteration;
                                }
                            }
                            lan::RecoveryAction::Resume => {
                                if worker_shutdown.load(Ordering::Acquire) { break; }
                                waiting_since = None;
                                // The common creation path verifies the pinned phone
                                // before admitting a replacement transport.
                                if pair_retry.waiting() {
                                    eprintln!("RECEIVER_PHASE=waiting_paired_phone");
                                }
                            }
                            lan::RecoveryAction::AdapterChanged => {
                                lan_failure = Some("Selected WLAN adapter changed; verify setup and start again".to_owned());
                                break;
                            }
                        }
                    }
                }
                if waiting_since.is_some() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                let receiving = receiver.as_ref().is_some_and(|r| phase(r.state()) == "receiving");
                let needs_restart = receiver.is_none() || manual_pending;
                let needs_check = needs_restart || (pinned_profile.is_some() && !receiving
                    && (was_receiving || interrupted || now.saturating_duration_since(last_pair_check) >= Duration::from_secs(5)));
                if needs_check {
                    if pair_retry.expired(now) {
                        lan_failure = Some("Selected phone pairing could not be verified within two minutes; check Bluetooth and start again".into());
                        break;
                    }
                    if !pair_retry.due(now) {
                        if new_reconnect { eprintln!("RECEIVER_PHASE=waiting_paired_phone"); }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    match verify_pinned() {
                        Ok(()) => {
                            pair_retry.reset();
                            last_pair_check = Instant::now();
                        }
                        Err(phone_profiles::PinnedPeerError::Denied(error)) => {
                            lan_failure = Some(error);
                            break;
                        }
                        Err(phone_profiles::PinnedPeerError::Unavailable(error)) => {
                            // No listener or invitations survive an unverified
                            // pairing. Retry only the same saved identity.
                            if !pair_retry.waiting() || new_reconnect {
                                eprintln!("RECEIVER_PHASE=waiting_paired_phone");
                            }
                            eprintln!("RECEIVER_ERROR pairing query: {error}");
                            if let Some(mut active) = receiver.take() {
                                active.shutdown().await;
                            }
                            projection_active = false;
                            was_receiving = false;
                            last_iteration = Instant::now();
                            pair_retry.failed(last_iteration);
                            continue;
                        }
                    }
                }
                if needs_restart {
                    if let Some(mut active) = receiver.take() {
                        active.shutdown().await;
                    }
                    if worker_shutdown.load(Ordering::Acquire) { break; }
                    if std::mem::take(&mut manual_pending) {
                        policy.request(Instant::now());
                    }
                    receiver = Some(make_receiver());
                    last_advertisement_report = None;
                    previous = None;
                    last_error = None;
                    last_blocked = None;
                    last_iteration = Instant::now();
                    was_receiving = false;
                } else {
                    was_receiving = receiving;
                }
                let receiver = receiver.as_mut().expect("verified receiver");
                let prior_phase = phase(receiver.state());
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
                if let Err(err) = receiver.state() {
                    // Display the typed transport error, not the gadget's Debug
                    // representation (which could contain network credentials).
                    let message = format!("RECEIVER_ERROR after={prior_phase}: {err}");
                    let now = Instant::now();
                    if last_error.as_ref().is_none_or(|(last, at)| {
                        last != &message || now.duration_since(*at) >= Duration::from_secs(5)
                    }) {
                        eprintln!("{message}");
                        last_error = Some((message, now));
                    }
                }
                if previous.as_ref() != Some(receiver.state()) {
                    eprintln!("RECEIVER_PHASE={}", phase(receiver.state()));
                    previous = Some(receiver.state().clone());
                }
                if std::env::var(control::ENABLED).as_deref()==Ok("1") {
                    if let Some(profile) = &pinned_profile {
                        use catplay_carplay::carplay_rx::sink::PhoneAdvertisement;
                        let observed = match receiver.child().phone_advertisement(profile.mac) {
                            PhoneAdvertisement::ObserverUnavailable => control::Advertisement::Unavailable,
                            PhoneAdvertisement::NotObserved => control::Advertisement::NotObserved,
                            PhoneAdvertisement::Advertised => control::Advertisement::Advertised,
                            PhoneAdvertisement::Ambiguous => control::Advertisement::Ambiguous,
                        };
                        let now = Instant::now();
                        if last_advertisement_report.is_none_or(|(last, at)| last != observed || now.duration_since(at) >= Duration::from_secs(2)) {
                            eprintln!("RECEIVER_PHONE_ADVERTISEMENT={}", observed.token());
                            last_advertisement_report = Some((observed, now));
                        }
                    }
                    use catplay_desktop::PresentationSource;
                    let active=sink_desktop.active_display().is_some();
                    if active!=projection_active {
                        projection_active=active;
                        eprintln!("RECEIVER_PROJECTION={}",if active {"active"} else {"inactive"});
                    }
                }
                // The paging task must have completed its actual retry
                // window. No log parsing or passive discovery qualifies.
                if fallback_enabled
                    && !worker_fallback_cancelled.load(Ordering::Acquire)
                    && !worker_reconnect.load(Ordering::Acquire)
                    && !worker_shutdown.load(Ordering::Acquire)
                    && !projection_active
                    && phase(receiver.state()) == "inviting"
                    && pinned_profile.as_ref().is_some_and(|profile|
                        receiver.child().bluetooth_page_outcome(profile.mac)
                            == Some(catplay_carplay_rx_gadget::BluetoothPageOutcome::RetryWindowElapsed))
                    && startup_shared.seal_startup_fallback()
                {
                    // The session lock and seal are mutually exclusive.
                    // Only after cleanup succeeds is a handoff emitted.
                    worker_handoff.store(true,Ordering::Release);
                    break;
                }
                tokio::select! {
                    _ = receiver.sleep() => {}
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
            if let Some(mut receiver) = receiver { receiver.shutdown().await; }
            let cleanup = ap.take().map_or(Ok(()), |a| a.cleanup());
            match (lan_failure, cleanup) {
                (Some(error), Err(cleanup)) => Err(format!("{error}; {cleanup}")),
                (Some(error), Ok(())) => Err(error),
                (None, result) => result,
            }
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
        if action==UiAction::ControlWindowRequested {
            if std::env::var(control::ENABLED).as_deref()==Ok("1") {
                eprintln!("RECEIVER_CONTROL=show");
                return Some("Control window requested; stop there to change connection setup".into());
            }
            return Some("Control window unavailable; use --setup".into());
        }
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
                fallback_cancelled.store(true, Ordering::Release);
                reconnect.store(true, Ordering::Release);
                Some("Restart requested; waiting for active session confirmation".into())
            }
            UiAction::SettingsChanged if input_changed => Some("Input endpoint changed; select Request reconnect to apply".into()),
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
            if handoff.load(Ordering::Acquire) && !fallback_cancelled.load(Ordering::Acquire) && !reconnect.load(Ordering::Acquire) {
                return Err(Box::new(control::FallbackHandoff));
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
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let gui_mode = args.is_empty() || args.as_slice() == ["--setup"];
    // Child receiver process inherits piped stdio from the diagnostic supervisor.
    let child_log_process = std::env::var_os("CATPLAY_NATIVE_LOG_CHILD").is_some();
    if !child_log_process {
        launcher::init_console(gui_mode);
    }
    #[cfg(windows)]
    catplay_desktop::bootstrap::enable_per_monitor_dpi();
    // Explicit offline credential-load preflight: never start networking,
    // Bluetooth, the presentation loop, or a signing listener.
    #[cfg(windows)]
    if gui_mode {
        if let Err(err) = setup::run() {
            report_error(err.as_ref());
            launcher::show_error("CatPlay setup", &format!("catplay-windows-receiver: {err}"));
            std::process::exit(1);
        }
        return;
    }
    if diagnostic_log::enabled(&args) {
        let result = (|| -> Result<i32, Box<dyn Error>> {
            let state = parse_args(&args)?.4;
            let root = state.or_else(|| std::env::var_os("LOCALAPPDATA").map(|p|PathBuf::from(p).join("CatPlay")));
            let root = root.ok_or("No local diagnostic directory; supply --state-dir or --no-file-log")?;
            let dir = root.join("logs");
            println!("Receiver diagnostic logs: {}",dir.display());
            Ok(diagnostic_log::run(&args,&dir)?)
        })();
        match result {
            Ok(code) => std::process::exit(code),
            Err(err) => { diagnostic_log::report_supervisor_failure(err.as_ref()); std::process::exit(1); }
        }
    }
    if args.first().is_some_and(|a|a=="--live") { args.retain(|a|a!="--no-file-log"); }
    let result = if args.as_slice() == ["--list-paired-peers"] {
        lan::list_paired_peers(false)
    } else if args.as_slice() == ["--list-paired-peers", "--all-paired-peers"] {
        lan::list_paired_peers(true)
    } else if args.first().map(String::as_str) == Some("--forget-phone") {
        (|| -> Result<(), Box<dyn Error>> {
            if args.len() != 3 || args[1] != "--state-dir" || args[2].is_empty() || args[2].starts_with("--") {
                return Err("usage: --forget-phone --state-dir DIR".into());
            }
            let paths = WirelessIdentityPaths::new(PathBuf::from(&args[2]));
            if let Some(name) = phone_profiles::forget_active_profile(&paths)? {
                println!("Forgot active phone profile '{name}'; pairing identity unchanged");
            } else {
                println!("Remembered phone forgotten; pairing identity unchanged");
            }
            Ok(())
        })()
    } else if args.first().map(String::as_str) == Some("--forget-profile") {
        (|| -> Result<(), Box<dyn Error>> {
            if args.len() != 4 || args[2] != "--state-dir" || args[3].is_empty() || args[3].starts_with("--") {
                return Err("usage: --forget-profile NAME --state-dir DIR".into());
            }
            let paths = WirelessIdentityPaths::new(PathBuf::from(&args[3]));
            let removed = phone_profiles::forget_profile_by_name(&paths, &args[1])?;
            println!("Forgot phone profile '{removed}'; pairing identity unchanged");
            Ok(())
        })()
    } else if args.first().map(String::as_str) == Some("--set-phone-preferences") {
        (|| -> Result<(), Box<dyn Error>> {
            if args.len() < 4 || args[1] != "--state-dir" || args[2].is_empty() || args[2].starts_with("--") {
                return Err("usage: --set-phone-preferences --state-dir DIR off|auto|fallback [PROFILE ...]".into());
            }
            let (auto, fallback) = match args[3].as_str() {
                "off" => (false, false),
                "auto" => (true, false),
                "fallback" => (true, true),
                _ => return Err("Expected off, auto, or fallback".into()),
            };
            let paths = WirelessIdentityPaths::new(PathBuf::from(&args[2]));
            phone_profiles::set_connection_preferences(&paths, &args[4..], auto, fallback)?;
            println!("Saved ordered phone connection preferences");
            Ok(())
        })()
    } else if args.first().map(String::as_str) == Some("--list-phone-profiles") {
        (|| -> Result<(), Box<dyn Error>> {
            if args.len() != 3 || args[1] != "--state-dir" || args[2].is_empty() || args[2].starts_with("--") {
                return Err("usage: --list-phone-profiles --state-dir DIR".into());
            }
            let paths = WirelessIdentityPaths::new(PathBuf::from(&args[2]));
            let entries = phone_profiles::list_profiles_readonly(&paths)?;
            if entries.is_empty() {
                println!("No saved phone profiles");
            } else {
                for (name, active) in entries {
                    println!("{} {}", if active { "*" } else { " " }, name);
                }
            }
            Ok(())
        })()
    } else if args.first().map(String::as_str) == Some("--check-existing-lan") {
        (|| -> Result<(), Box<dyn Error>> {
            if args.len() != 3 {
                return Err("usage: --check-existing-lan IFACE SSID".into());
            }
            lan::snapshot(&args[1], &args[2])?;
            println!("Existing LAN preflight passed (no radio actions)");
            Ok(())
        })()
    } else if args.first().map(String::as_str) == Some("--check-local-mfi-dir") {
        (|| -> Result<(), Box<dyn Error>> {
            if args.len() != 2 || args[1].is_empty() || args[1].starts_with("--") {
                return Err("usage: --check-local-mfi-dir DIR".into());
            }
            let device = open_signer(&Signer::LocalDir(PathBuf::from(&args[1])))?;
            if device.read_certificate()?.is_empty() {
                return Err("MFi backend returned empty certificate".into());
            }
            println!("Local MFi credential load passed (no credentials logged; no radio actions)");
            Ok(())
        })()
    } else {
        run(&args)
    };
    bootstrap::mark_shutdown_complete();
    if let Err(err) = result {
        if err.is::<control::FallbackHandoff>() {
            std::process::exit(control::FALLBACK_EXIT);
        }
        report_error(err.as_ref());
        std::process::exit(1);
    }
}

#[cfg(test)]
mod signer_tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn fresh_hotspot_passphrase_is_generated_and_reused() {
        let dir = std::env::temp_dir().join(format!("catplay-hotspot-test-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let paths = WirelessIdentityPaths::new(&dir);
        assert!(paths.load_wifi_passphrase().unwrap().is_none());
        let password = paths.load_or_create_wifi_passphrase().unwrap();
        assert_eq!(password.len(), 32);
        assert!(password.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(paths.load_or_create_wifi_passphrase().unwrap(), password);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_signer_with_spaces_and_following_options() {
        let (_, _, _, signer, state, _, mode, _, _) = parse_args(&args(&[
            "--live", "adapter", "WiFi", "Lab", "--local-mfi-dir",
            "C:/a directory", "--state-dir", "C:/state",
        ])).unwrap();
        assert_eq!(signer, Signer::LocalDir(PathBuf::from("C:/a directory")));
        assert_eq!(state, Some(PathBuf::from("C:/state")));
        assert_eq!(mode, NetworkMode::Hotspot);
    }

    #[test]
    fn remembered_peer_options_are_explicit_and_order_independent() {
        let base = ["--live", "default", "WiFi", "Lab", "127.0.0.1:19002", "--existing-lan", "--state-dir", "state"];
        for extra in [["--choose-phone", "--all-paired-peers"], ["--all-paired-peers", "--choose-phone"]] {
            let mut v = args(&base);
            v.extend(args(&extra));
            let options = parse_args(&v).unwrap().8;
            assert!(options.choose && options.all_paired && !options.forget);
        }
        let mut v = args(&base);
        v.extend(args(&["--forget-phone", "--all-paired-peers"]));
        let options = parse_args(&v).unwrap().8;
        assert!(options.forget && options.all_paired && !options.choose);
        let mut v = args(&base);
        v.extend(args(&["--forget-phone", "--choose-phone"]));
        assert!(parse_args(&v).is_err());
        assert!(parse_args(&args(&["--live", "default", "WiFi", "Lab", "127.0.0.1:19002", "--choose-phone"])).is_err());
    }

    #[test]
    fn named_phone_profile_arguments_enforce_exclusivity_and_state_dir() {
        let base = ["--live", "default", "WiFi", "Home", "127.0.0.1:19002", "--existing-lan", "--state-dir", "state"];
        let mut v = args(&base);
        v.extend(args(&["--phone", " Work iPhone "]));
        let opts = parse_args(&v).unwrap().8;
        assert_eq!(opts.select_profile.as_deref(), Some("Work iPhone"));

        let mut named = args(&base);
        named.extend(args(&["--choose-phone", "--profile-name", "Personal"]));
        let opts = parse_args(&named).unwrap().8;
        assert!(opts.choose && opts.profile_name.as_deref() == Some("Personal"));

        for conflict in [
            vec!["--phone", "Work", "--choose-phone"],
            vec!["--phone", "Work", "--forget-phone"],
            vec!["--phone", "Work", "--all-paired-peers"],
            vec!["--phone", "Work", "--profile-name", "Other"],
            vec!["--phone", "Work", "--phone", "Other"],
            vec!["--profile-name", "A", "--profile-name", "B"],
            vec!["--phone", "--bad-flag"],
            vec!["--phone", ""],
        ] {
            let mut bad = args(&base);
            bad.extend(args(&conflict));
            assert!(parse_args(&bad).is_err(), "expected failure for {conflict:?}");
        }

        // Requires --state-dir and --existing-lan.
        assert!(parse_args(&args(&[
            "--live", "default", "WiFi", "Home", "127.0.0.1:19002", "--existing-lan", "--phone", "Work",
        ])).is_err());
        assert!(parse_args(&args(&[
            "--live", "default", "WiFi", "Home", "127.0.0.1:19002", "--existing-lan", "--profile-name", "Work",
        ])).is_err());
        assert!(parse_args(&args(&[
            "--live", "default", "WiFi", "Home", "127.0.0.1:19002", "--state-dir", "state", "--phone", "Work",
        ])).is_err());
    }

    #[test]
    fn wifi_direct_mode_is_exclusive_and_validates_iface_and_ssid() {
        let base = ["--live", "default", "auto", "CatPlay", "--local-mfi-dir", "DIR", "--wifi-direct"];
        let parsed = parse_args(&args(&base)).unwrap();
        assert_eq!(parsed.6, NetworkMode::WifiDirect);
        assert_eq!(parsed.1, "auto");
        assert_eq!(parsed.2, "CatPlay");
        // An explicit virtual-adapter selector parses the same way; its
        // inventory validation happens in the read-only preflight.
        let mut explicit = args(&base);
        explicit[2] = "{12345678-1234-1234-1234-1234567890AB}".into();
        assert_eq!(parse_args(&explicit).unwrap().6, NetworkMode::WifiDirect);
        // The two network modes are mutually exclusive in either order.
        for extra in [["--existing-lan"], ["--wifi-direct"]] {
            let mut v = args(&base);
            v.extend(args(&extra));
            assert!(parse_args(&v).is_err(), "expected failure for {extra:?}");
        }
        let mut lan_first = args(&["--live", "default", "WiFi", "Home", "--local-mfi-dir", "DIR", "--existing-lan"]);
        lan_first.push("--wifi-direct".into());
        assert!(parse_args(&lan_first).is_err());
        // Existing-LAN phone-selection options cannot leak into hotspot mode.
        for extra in [&["--choose-phone"] as &[&str], &["--all-paired-peers"], &["--gui-phone-picker"], &["--phone", "Work"]] {
            let mut v = args(&base);
            v.extend(args(extra));
            assert!(parse_args(&v).is_err(), "expected failure for {extra:?}");
        }
        // IFACE (or auto) and a 1-32 byte SSID are required.
        for (iface, ssid) in [(" ", "CatPlay"), ("auto", ""), ("auto", &"x".repeat(33))] {
            let mut v = args(&base);
            v[2] = iface.into();
            v[3] = ssid.into();
            assert!(parse_args(&v).is_err(), "expected failure for iface={iface:?} ssid={ssid:?}");
        }
        assert!(parse_args(&args(&["--live", "default", "auto", &"x".repeat(32), "--local-mfi-dir", "DIR", "--wifi-direct"])).is_ok());
    }

    #[test]
    fn explicit_existing_lan_mode() {
        let (_, _, _, _, _, _, mode, _, _) = parse_args(&args(&[
            "--live", "default", "WiFi", "Home", "127.0.0.1:19002", "--existing-lan"
        ])).unwrap();
        assert_eq!(mode, NetworkMode::ExistingLan);
    }

    #[test]
    fn multitouch_is_explicit_opt_in() {
        let base = ["--live", "adapter", "WiFi", "Lab", "127.0.0.1:19002"];
        assert!(!parse_args(&args(&base)).unwrap().7);
        let mut opted_in = args(&base);
        opted_in.push("--multitouch".into());
        assert!(parse_args(&opted_in).unwrap().7);
    }

    #[test]
    fn microphone_cli_remains_explicit_opt_in_and_fail_closed() {
        let base = ["--live", "adapter", "WiFi", "Lab", "127.0.0.1:19002"];
        assert!(!parse_args(&args(&base)).unwrap().5);
        let mut opted_in = args(&base);
        opted_in.push("--microphone".into());
        if cfg!(feature = "desktop-mic") {
            assert!(parse_args(&opted_in).unwrap().5);
        } else {
            assert!(parse_args(&opted_in).is_err());
        }
    }

    #[test]
    fn existing_loopback_syntax_still_works() {
        let (signer, consumed) = parse_signer(&args(&["127.0.0.1:19002"])).unwrap();
        assert_eq!(signer, Signer::Remote("127.0.0.1:19002".parse().unwrap()));
        assert_eq!(consumed, 1);
    }

    #[test]
    fn rejects_invalid_or_ambiguous_signer_arguments() {
        for values in [vec![], vec!["--local-mfi-dir"], vec!["--local-mfi-dir", "--state-dir"],
            vec!["192.0.2.1:19002"], vec!["127.0.0.1:0"]] {
            assert!(parse_signer(&args(&values)).is_err());
        }
        assert!(parse_args(&args(&["--live", "adapter", "WiFi", "Lab",
            "127.0.0.1:19002", "--local-mfi-dir", "dir"])).is_err());
    }
}
