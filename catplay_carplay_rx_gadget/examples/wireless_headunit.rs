//! Headless wireless receiver bring-up probe. Requires an explicitly approved lab
//! radio configuration and a private, authenticated tunnel to the MFi backend.
use std::{error::Error, net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::{AirPlayReceiverSink, sink::AirPlayServerShared},
    msg::{Display, InfoMessageResponse},
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::{ScreenReceiverSink, ScreenReceiverSinkBox},
    video::EncodedVideoFrame,
};
use catplay_carplay_rx_gadget::CarPlayWirelessGadget;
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

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 5 || args[0] != "--live" {
        return Err("usage: wireless_headunit --live HCI IFACE SSID LOOPBACK_MFI_ADDR; set CATPLAY_LAB_WIFI_PASSWORD".into());
    }
    let addr = signer_address(&args[4])?;
    let password = std::env::var("CATPLAY_LAB_WIFI_PASSWORD")?;
    if !(8..=63).contains(&password.len()) {
        return Err("expected WPA passphrase of 8-63 bytes".into());
    }
    let mfi = Arc::new(MfiDeviceRemoteClient::new(addr.to_string())?);
    if mfi.read_certificate()?.is_empty() {
        return Err("MFi backend returned empty certificate".into());
    }
    eprintln!("MFi certificate available (not logged)");
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut receiver = CarPlayWirelessGadget::new(
            HomekitStorageFile::memory(), Some(mfi), AirPlayServerShared::new(),
            "CatPlay Laptop Lab", &args[1], &args[2], &args[3], Some(&password),
            true, None, None, || Probe,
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
}
