//! Explicit bench-only wired CarPlay probe. No device discovery, USB changes,
//! pairing, driver manipulation, or automatic reconnection.
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("wired_host_probe is supported only on Linux");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    linux::run()
}

#[cfg(target_os = "linux")]
mod linux {
    use async_trait::async_trait;
    use catplay_carplay::{
        carplay_rx::AirPlayReceiverSink,
        msg::{Display, InfoMessageResponse},
        rtsp_frame::{RtspError, RtspResult},
        screen::rx::{ScreenReceiverSink, ScreenReceiverSinkBox},
        video::EncodedVideoFrame,
    };
    use catplay_carplay_rx_gadget::{CarPlaySessionIdentity, HostUsbAttachment, SystemMux, resolve_paired_host_ncm};
    use catplay_hap::HomekitStorageFile;
    use catplay_mfi::{MfiDevice, server::MfiDeviceRemoteClient};
    use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
    use std::{error::Error, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

    const USAGE: &str = "wired_host_probe --probe UDID SYSNAME BUS DEV AV_IFACE\n\
wired_host_probe --live UDID SYSNAME BUS DEV AV_IFACE ADVERTISED_IFACE PORT LOOPBACK_MFI_ADDR\n\
All interface numbers are decimal, taken from USB descriptors. Configuration 6 and an existing pairing are prerequisites.\n\
--probe is read-only; --live opens one session with an ephemeral AirPlay identity. No driver/config changes or auto-retry.";

    struct Args {
        udid: String,
        attachment: HostUsbAttachment,
        live: Option<Live>,
    }
    struct Live {
        advertised: u8,
        port: u16,
        signer: SocketAddr,
    }

    fn parse(args: &[String]) -> Result<Args, Box<dyn Error>> {
        let live = match args.first().map(String::as_str) {
            Some("--probe") if args.len() == 6 => None,
            Some("--live") if args.len() == 9 => {
                let signer: SocketAddr = args[8].parse()?;
                let port: u16 = args[7].parse()?;
                if !signer.ip().is_loopback() || signer.port() == 0 || port == 0 {
                    return Err("require nonzero receiver port and numeric loopback MFi endpoint".into());
                }
                Some(Live {
                    advertised: args[6].parse()?,
                    port,
                    signer,
                })
            }
            _ => return Err(USAGE.into()),
        };
        Ok(Args {
            udid: args[1].clone(),
            attachment: HostUsbAttachment {
                sysname: args[2].clone(),
                busnum: args[3].parse()?,
                devnum: args[4].parse()?,
                control_interface: args[5].parse()?,
            },
            live,
        })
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
            eprintln!("SCREEN_OPEN");
            Ok(())
        }
        async fn process_frame(&mut self, frame: EncodedVideoFrame) -> RtspResult<()> {
            self.0 += 1;
            if self.0 == 1 || self.0 % 120 == 0 {
                eprintln!("FRAMES={} DIMENSIONS={}x{}", self.0, frame.width, frame.height);
            }
            Ok(())
        }
    }

    pub fn run() -> Result<(), Box<dyn Error>> {
        let raw: Vec<_> = std::env::args().skip(1).collect();
        if raw == ["--help"] || raw == ["-h"] {
            println!("{USAGE}");
            return Ok(());
        }
        let args = parse(&raw)?;
        let ncm = resolve_paired_host_ncm(&args.attachment, &args.udid)?;
        println!("NCM_INTERFACE={} IFINDEX={}", ncm.name, ncm.ifindex);
        let Some(live) = args.live else {
            return Ok(());
        };
        let mfi = Arc::new(MfiDeviceRemoteClient::new(live.signer.to_string())?);
        if mfi.read_certificate()?.is_empty() {
            return Err("MFi certificate unavailable".into());
        }
        eprintln!("MFI_AVAILABLE");
        let mux = SystemMux::new(PathBuf::from("/var/run/usbmuxd"));
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async move {
                let bound = mux.open_bound_carkit(&args.udid, args.attachment).await?;
                eprintln!("CARKIT_AUTHENTICATED");
                let identity = CarPlaySessionIdentity {
                    display_name: "CatPlay USB Lab".into(),
                    ..Default::default()
                };
                let iap2 = bound.into_iap2(mfi, identity, live.advertised)?;
                iap2.run_projection_until(live.port, HomekitStorageFile::memory(), || Probe, async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
                Ok::<(), Box<dyn Error>>(())
            })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        fn args(s: &str) -> Vec<String> {
            s.split_ascii_whitespace().map(str::to_owned).collect()
        }
        #[test]
        fn explicit_modes_and_loopback_only() {
            assert!(parse(&[]).is_err());
            assert!(
                parse(&args("--probe abc 1-2 1 3 4"))
                    .unwrap()
                    .live
                    .is_none()
            );
            assert!(
                parse(&args("--live abc 1-2 1 3 4 1 7000 127.0.0.1:1234"))
                    .unwrap()
                    .live
                    .is_some()
            );
            assert!(parse(&args("--live abc 1-2 1 3 4 1 7000 192.0.2.1:1234")).is_err());
            assert!(parse(&args("--live abc 1-2 1 3 4 1 0 127.0.0.1:1234")).is_err());
            assert!(parse(&args("--probe abc 1-2 1 3 256")).is_err());
        }
    }
}
