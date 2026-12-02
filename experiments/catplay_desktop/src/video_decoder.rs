//! Live decoder selection. Software remains available for comparison and
//! platforms without Media Foundation. Decoder and output queue live on the
//! presentation thread, so COM objects never cross apartments.
use crate::{Frame, software::{DecodedFrame, H264Decoder}};
use std::{error::Error, time::Instant};

type Output = (Instant, DecodedFrame);
type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub(crate) enum LiveDecoder {
    Software(H264Decoder),
    #[cfg(windows)]
    MediaFoundation(crate::media_foundation::Decoder),
}

impl LiveDecoder {
    pub(crate) fn new(_dimensions: (u16, u16)) -> Result<Self> {
        let requested = std::env::var("CATPLAY_VIDEO_DECODER").unwrap_or_else(|_| "auto".into());
        match requested.as_str() {
            "openh264" => Ok(Self::Software(H264Decoder::new()?)),
            "auto" | "media-foundation" => {
                #[cfg(windows)]
                match crate::media_foundation::Decoder::new(_dimensions) {
                    Ok(decoder) => return Ok(Self::MediaFoundation(decoder)),
                    Err(error) if requested == "auto" => {
                        eprintln!("video_backend: Media Foundation unavailable: {error}; using OpenH264");
                    }
                    Err(error) => return Err(error),
                }
                if requested == "media-foundation" {
                    return Err("Media Foundation unavailable on this platform".into());
                }
                Ok(Self::Software(H264Decoder::new()?))
            }
            _ => Err("CATPLAY_VIDEO_DECODER must be auto, media-foundation or openh264".into()),
        }
    }

    pub(crate) fn backend(&self) -> &'static str {
        match self {
            Self::Software(_) => "openh264",
            #[cfg(windows)]
            Self::MediaFoundation(_) => "media-foundation",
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
            Self::Software(d) => Ok(d.decode(packet)?.map(|frame| (deadline, frame))),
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
