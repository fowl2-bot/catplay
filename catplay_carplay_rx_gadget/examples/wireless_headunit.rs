//! Headless wireless receiver bring-up probe. Requires an explicitly approved lab
//! radio configuration and a private, authenticated tunnel to the MFi backend.
use std::{error::Error, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::{AirPlayReceiverSink, sink::AirPlayServerShared},
    msg::{Display, InfoMessageResponse},
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::{ScreenReceiverSink, ScreenReceiverSinkBox},
    video::EncodedVideoFrame,
};
use catplay_carplay_rx_gadget::{CarPlayWirelessGadget, WirelessIdentityPaths};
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

fn parse_args(args: &[String]) -> Result<(String, String, String, String, Option<PathBuf>), Box<dyn Error>> {
    if args.len() < 5 || args[0] != "--live" {
        return Err(
            "usage: wireless_headunit --live HCI IFACE SSID LOOPBACK_MFI_ADDR [--state-dir DIR]; set CATPLAY_LAB_WIFI_PASSWORD or use --state-dir".into(),
        );
    }
    let mut state_dir = std::env::var_os("CATPLAY_RECEIVER_STATE_DIR").map(PathBuf::from);
    let mut i = 5;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                i += 1;
                let dir = args.get(i).ok_or("--state-dir requires a value")?;
                state_dir = Some(PathBuf::from(dir));
            }
            unknown => return Err(format!("unknown argument: {unknown}").into()),
        }
        i += 1;
    }
    Ok((args[1].clone(), args[2].clone(), args[3].clone(), args[4].clone(), state_dir))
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (hci, iface, ssid, mfi_addr, state_dir) = parse_args(&args)?;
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

    let mfi = Arc::new(MfiDeviceRemoteClient::new(addr.to_string())?);
    if mfi.read_certificate()?.is_empty() {
        return Err("MFi backend returned empty certificate".into());
    }
    eprintln!("MFi certificate available (not logged)");
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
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
                eprintln!("receiver state changed; error={}", receiver.state().is_err());
                previous = Some(receiver.state().clone());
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signer_must_be_private_loopback() {
        assert!(signer_address("127.0.0.1:9000").is_ok());
        assert!(signer_address("[::1]:9000").is_ok());
        for bad in ["0.0.0.0:9000", "192.168.1.1:9000", "127.0.0.1:0", "localhost:9000"] {
            assert!(signer_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_args_accepts_optional_state_dir() {
        let args = ["--live", "hci0", "wlan0", "ssid", "127.0.0.1:19002", "--state-dir", "/tmp/state"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let (_, _, _, _, state) = parse_args(&args).unwrap();
        assert_eq!(state, Some(PathBuf::from("/tmp/state")));
    }
}
