//! Software H.264 backend for the synthetic proof. No external media is loaded.
use openh264::{
    decoder::Decoder,
    encoder::{Encoder, FrameType},
    formats::{RgbSliceU8, YUVBuffer, YUVSource},
};

use crate::{Admission, Frame, VideoQueue};

pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 192;

pub fn pattern(t: usize) -> Vec<u8> {
    pattern_sized(t, WIDTH, HEIGHT)
}

fn pattern_sized(t: usize, width: usize, height: usize) -> Vec<u8> {
    let mut rgb = vec![0; width * height * 3];
    for y in 0..height {
        for x in 0..width {
            let i = (y * width + x) * 3;
            rgb[i] = ((x + t) % 256) as u8;
            rgb[i + 1] = ((y + t) % 256) as u8;
            rgb[i + 2] = ((x / 40 + y / 24) % 2 * 180) as u8;
        }
    }
    rgb
}

/// Decoded RGB frame tagged with its decoding generation. A presentation
/// consumer must discard old generations before submitting to the display.
pub struct DecodedFrame {
    pub ownership_epoch: u64,
    pub generation: u64,
    pub pts_us: u64,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    #[cfg(all(windows, feature = "desktop"))]
    pub(crate) gpu: Option<crate::gpu_present::GpuFrame>,
}

/// Software fallback for offline testing, shared by synthetic and receiver
/// consumers. The caller owns generation admission and requests an IDR on
/// decode failure; only the current decoding chain may be used.
impl DecodedFrame {
    pub(crate) fn raster_len(&self) -> usize {
        #[cfg(all(windows, feature = "desktop"))]
        if self.gpu.is_some() { return self.width.saturating_mul(self.height); }
        self.pixels.len()
    }
}

pub struct H264Decoder {
    decoder: Decoder,
    generation: Option<u64>,
}
impl H264Decoder {
    pub fn new() -> Result<Self, openh264::Error> {
        Ok(Self {
            decoder: Decoder::new()?,
            generation: None,
        })
    }
    pub fn reset(&mut self) -> Result<(), openh264::Error> {
        self.generation = None;
        self.decoder = Decoder::new()?;
        Ok(())
    }
    pub fn decode(&mut self, packet: &Frame) -> Result<Option<DecodedFrame>, openh264::Error> {
        if self.generation != Some(packet.generation) {
            if !packet.keyframe {
                return Ok(None);
            }
            self.reset()?;
            self.generation = Some(packet.generation);
        }
        let frame = match self.decoder.decode(&packet.annex_b) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(e) => {
                self.generation = None;
                return Err(e);
            }
        };
        let (w, h) = frame.dimensions();
        // Limit application-owned RGB allocations. This does not sandbox the
        // codec's internal allocations; no untrusted live input in Phase A/B.
        if w == 0 || h == 0 || w > 1920 || h > 1080 {
            return Ok(None);
        }
        let mut rgb = vec![0; w * h * 3];
        frame.write_rgb8(&mut rgb);
        Ok(Some(DecodedFrame {
            ownership_epoch: packet.ownership_epoch,
            generation: packet.generation,
            pts_us: packet.pts_us,
            width: w,
            height: h,
            #[cfg(all(windows, feature = "desktop"))]
            gpu: None,
            pixels: rgb
                .chunks_exact(3)
                .map(|p| u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2]))
                .collect(),
        }))
    }
}

pub struct SyntheticEncoder {
    encoder: Encoder,
    frame: usize,
    width: usize,
    height: usize,
    phase: usize,
    period_us: u64,
}
impl SyntheticEncoder {
    pub fn new() -> Result<Self, openh264::Error> {
        Self::with_preview_pattern(false)
    }
    /// Portrait variant for the second offline synthetic source.
    pub fn with_preview_pattern(portrait: bool) -> Result<Self, openh264::Error> {
        Ok(Self {
            encoder: Encoder::new()?,
            frame: 0,
            width: if portrait { HEIGHT } else { WIDTH },
            height: if portrait { WIDTH } else { HEIGHT },
            phase: if portrait { 109 } else { 0 },
            period_us: if portrait { 50_000 } else { 33_333 },
        })
    }
    pub fn request_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }
    pub fn next_packet(&mut self, ownership_epoch: u64, generation: u64) -> Result<Option<Frame>, openh264::Error> {
        let rgb = pattern_sized(self.frame.wrapping_add(self.phase), self.width, self.height);
        self.frame = self.frame.wrapping_add(3);
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (self.width, self.height)));
        let encoded = self.encoder.encode(&yuv)?;
        if encoded.frame_type() == FrameType::Skip {
            return Ok(None);
        }
        Ok(Some(Frame {
            codec: crate::VideoCodec::H264,
            ownership_epoch,
            generation,
            pts_us: (self.frame as u64).saturating_mul(self.period_us) / 3,
            keyframe: encoded.frame_type() == FrameType::IDR,
            annex_b: encoded.to_vec(),
        }))
    }
}

pub struct SyntheticVideo {
    encoder: SyntheticEncoder,
    decoder: H264Decoder,
    generation: u64,
    queue: VideoQueue,
}
impl SyntheticVideo {
    pub fn new() -> Result<Self, openh264::Error> {
        let mut queue = VideoQueue::new(4, 2 * 1024 * 1024);
        queue.start(1);
        Ok(Self {
            encoder: SyntheticEncoder::new()?,
            decoder: H264Decoder::new()?,
            generation: 1,
            queue,
        })
    }
    pub fn next_rgb(&mut self) -> Result<Option<Vec<u32>>, openh264::Error> {
        let Some(frame) = self.encoder.next_packet(1, self.generation)? else {
            return Ok(None);
        };
        match self.queue.push(frame) {
            Admission::Accepted => {}
            Admission::ResetAndRequestKeyframe => {
                self.generation += 1;
                self.queue.start(self.generation);
                self.decoder.reset()?;
                self.encoder.request_keyframe();
                return Ok(None);
            }
            Admission::AwaitingKeyframe => {
                self.encoder.request_keyframe();
                return Ok(None);
            }
            Admission::Stale => return Ok(None),
        }
        let Some(packet) = self.queue.pop() else { return Ok(None) };
        Ok(self
            .decoder
            .decode(&packet)?
            .filter(|f| (f.width, f.height) == (WIDTH, HEIGHT))
            .map(|f| f.pixels))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn synthetic_h264_round_trip() {
        let mut v = SyntheticVideo::new().unwrap();
        let mut decoded = 0;
        for _ in 0..8 {
            if let Some(f) = v.next_rgb().unwrap() {
                assert_eq!(f.len(), WIDTH * HEIGHT);
                assert!(f.iter().any(|&p| p != 0));
                decoded += 1;
            }
        }
        assert!(decoded > 0);
    }
}
