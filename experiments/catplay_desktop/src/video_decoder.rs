//! Live decoder selection. Software remains available for comparison and
//! platforms without Media Foundation. Decoder and output queue live on the
//! presentation thread, so COM objects never cross apartments.
//!
//! Backend selection is driven by [`crate::video_acceleration`], which provides
//! fail-closed capability decisions that can be tested without GPU hardware.
//! Actual D3D11/Media Foundation runtime validation remains a Windows hardware
//! gate and is not claimed by this offline selection logic.
use crate::{
    Frame,
    software::{DecodedFrame, H264Decoder},
    video_acceleration::{resolve_backend, BackendCandidate, BackendRequest, PlatformVideoCapabilities},
};
use std::{error::Error, time::Instant};

type Output = (Instant, DecodedFrame);
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DecoderStats {
    pub outputs: u64,
    pub gpu_surfaces: u64,
    pub decode_us: u64,
    pub decode_max_us: u64,
    pub copy_us: u64,
    pub copy_max_us: u64,
    pub buffered: usize,
    pub ready: usize,
}

impl DecoderStats {
    pub fn log(&self) {
        let n = self.outputs.max(1) as f64;
        eprintln!("video_mft: outputs={} gpu_surfaces={} buffered={} ready={} input_to_output_mean_ms={:.2} input_to_output_max_ms={:.2} copy_rgb_mean_ms={:.2} copy_rgb_max_ms={:.2}",
            self.outputs,self.gpu_surfaces,self.buffered,self.ready,self.decode_us as f64/n/1000.,self.decode_max_us as f64/1000.,self.copy_us as f64/n/1000.,self.copy_max_us as f64/1000.);
    }
}

pub(crate) enum LiveDecoder {
    Software(H264Decoder),
    #[cfg(windows)]
    MediaFoundation(crate::media_foundation::Decoder),
}

impl LiveDecoder {
    pub(crate) fn new(_dimensions: (u16, u16), allow_hevc: bool) -> Result<Self> {
        let requested = std::env::var("CATPLAY_VIDEO_DECODER").unwrap_or_else(|_| "auto".into());
        let request = BackendRequest::parse(&requested)?;
        let plan = resolve_backend(request, PlatformVideoCapabilities::current(), allow_hevc);
        if let Some(blocker) = plan.capability.fail_closed_blocker() {
            return Err(blocker.into());
        }
        let mut last_error: Option<Box<dyn Error>> = None;
        for candidate in plan.candidates {
            match candidate {
                BackendCandidate::OpenH264Software => return Ok(Self::Software(H264Decoder::new()?)),
                #[cfg(windows)]
                BackendCandidate::MediaFoundationH264 { d3d11, direct_present } => {
                    match crate::media_foundation::Decoder::new(_dimensions, d3d11, direct_present) {
                        Ok(decoder) => return Ok(Self::MediaFoundation(decoder)),
                        Err(error) if plan.allow_software_fallback => {
                            eprintln!("video_backend: Media Foundation unavailable: {error}; using OpenH264");
                            last_error = Some(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
                #[cfg(windows)]
                BackendCandidate::MediaFoundationHevcD3d11Probe { direct_present } => {
                    match crate::media_foundation::Decoder::new(_dimensions, true, direct_present)
                        .and_then(|mut decoder| {
                            decoder.enable_hevc()?;
                            Ok(decoder)
                        }) {
                        Ok(decoder) => return Ok(Self::MediaFoundation(decoder)),
                        Err(error) => {
                            // Fail closed for HEVC claim, but keep H.264/software
                            // fallback when the selection plan allows it.
                            eprintln!("video_backend: automatic HEVC unavailable: {error}; retaining H264 fallback");
                            last_error = Some(error);
                        }
                    }
                }
                #[cfg(not(windows))]
                BackendCandidate::MediaFoundationH264 { .. }
                | BackendCandidate::MediaFoundationHevcD3d11Probe { .. } => {
                    let err = "Media Foundation unavailable on this platform";
                    if plan.allow_software_fallback {
                        eprintln!("video_backend: {err}; using OpenH264");
                        last_error = Some(err.into());
                    } else {
                        return Err(err.into());
                    }
                }
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        Err("no video decoder backend available".into())
    }

    /// No capability is published until the selected DXGI decoder path has
    /// decoded the probe. Explicit backend selection still takes precedence.
    pub(crate) fn enable_hevc_if_available(&mut self, allowed: bool) -> bool {
        if !allowed { return false; }
        #[cfg(windows)]
        if let Self::MediaFoundation(decoder) = self {
            if decoder.hevc_enabled() { return true; }
            return match decoder.enable_hevc() {
                Ok(()) => true,
                Err(error) => { eprintln!("video_backend: HEVC disabled: {error}"); false }
            };
        }
        eprintln!("video_backend: HEVC disabled: selected decoder does not support HEVC");
        false
    }

    pub(crate) fn backend(&self) -> &'static str {
        match self {
            Self::Software(_) => "openh264",
            #[cfg(windows)]
            Self::MediaFoundation(d) => d.backend(),
        }
    }

    #[cfg(windows)]
    pub(crate) fn presenter(&self, hwnd: windows::Win32::Foundation::HWND, size: (usize,usize)) -> Result<Option<crate::gpu_present::Presenter>> {
        match self {
            Self::MediaFoundation(d) => d.presenter(hwnd,size),
            Self::Software(_) => Ok(None),
        }
    }
    pub(crate) fn take_stats(&mut self) -> Option<DecoderStats> {
        match self {
            Self::Software(_) => None,
            #[cfg(windows)]
            Self::MediaFoundation(d) => Some(d.take_stats()),
        }
    }

    pub(crate) fn reset(&mut self) -> Result<()> {
        match self {
            Self::Software(d) => Ok(d.reset()?),
            #[cfg(windows)]
            Self::MediaFoundation(d) => d.reset(),
        }
    }

    pub(crate) fn resize(&mut self, _dimensions: (u16, u16)) -> Result<()> {
        match self {
            Self::Software(d) => Ok(d.reset()?),
            #[cfg(windows)]
            Self::MediaFoundation(d) => d.resize(_dimensions),
        }
    }

    pub(crate) fn decode(&mut self, deadline: Instant, packet: &Frame) -> Result<Option<Output>> {
        match self {
            Self::Software(d) => {
                if packet.codec != crate::VideoCodec::H264 { return Err("OpenH264 cannot decode HEVC".into()); }
                Ok(d.decode(packet)?.map(|frame| (deadline, frame)))
            },
            #[cfg(windows)]
            Self::MediaFoundation(d) => d.decode(deadline, packet),
        }
    }

    pub(crate) fn pop_ready(&mut self) -> Option<Output> {
        match self {
            Self::Software(_) => None,
            #[cfg(windows)]
            Self::MediaFoundation(d) => d.pop_ready(),
        }
    }
}
