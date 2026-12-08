//! Independent synthetic H.264 producers for the offline split preview.
//! No receiver, network, audio device, or microphone is instantiated.
use crate::{
    Admission, VideoQueue,
    software::{H264Decoder, SyntheticEncoder},
    split::{Contact, Pane, Raster, Session, Surface},
};

pub struct PreviewFrame {
    pub session: Session,
    pub pts_us: u64,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}
impl PreviewFrame {
    pub fn raster(&self) -> Raster<'_> {
        Raster {
            session: self.session,
            width: self.width,
            height: self.height,
            pixels: &self.pixels,
        }
    }
}

pub fn surface(pane: Pane, incarnation: u64) -> Surface {
    Surface {
        session: Session {
            pane,
            incarnation,
            generation: 1,
        },
        display: if pane == Pane::A { (800, 480) } else { (480, 800) },
    }
}

/// Every instance owns its encoder, decoder, queue and source clock. A fatal
/// discontinuity retires the instance; the adapter must install a new incarnation.
pub struct Producer {
    surface: Surface,
    encoder: SyntheticEncoder,
    decoder: H264Decoder,
    queue: VideoQueue,
}
impl Producer {
    pub fn new(surface: Surface) -> Result<Self, openh264::Error> {
        let mut queue = VideoQueue::new(4, 2 * 1024 * 1024);
        queue.start(surface.session.generation);
        Ok(Self {
            surface,
            encoder: SyntheticEncoder::with_preview_pattern(surface.session.pane == Pane::B)?,
            decoder: H264Decoder::new()?,
            queue,
        })
    }
    pub fn step(&mut self) -> Result<Option<PreviewFrame>, String> {
        let session = self.surface.session;
        let Some(packet) = self
            .encoder
            .next_packet(session.incarnation, session.generation)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        match self.queue.push(packet) {
            Admission::Accepted => {}
            Admission::AwaitingKeyframe => {
                self.encoder.request_keyframe();
                return Ok(None);
            }
            other => return Err(format!("synthetic queue discontinuity: {other:?}")),
        }
        let Some(packet) = self.queue.pop() else {
            return Ok(None);
        };
        let frame = self.decoder.decode(&packet).map_err(|e| e.to_string())?;
        Ok(frame
            .filter(|f| f.ownership_epoch == session.incarnation && f.generation == session.generation)
            .map(|decoded| PreviewFrame {
                session,
                pts_us: decoded.pts_us,
                width: decoded.width,
                height: decoded.height,
                pixels: decoded.pixels,
            }))
    }
}

/// Sink boundary for synthetic events. A stale release must never be
/// addressed to a newly installed producer in the same presentation slot.
pub fn touch_report(target: Session, contact: Contact) -> Option<[u8; 5]> {
    (target == contact.session)
        .then(|| catplay_hid::TouchScreenSingleReport::new(contact.down, contact.point.0, contact.point.1).to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split::{Layout, Router};
    fn next(p: &mut Producer) -> PreviewFrame {
        (0..8)
            .find_map(|_| p.step().unwrap())
            .expect("decoded frame")
    }
    #[test]
    fn independent_h264_sources_stall_and_replace_without_crossing() {
        let a = surface(Pane::A, 1);
        let b = surface(Pane::B, 1);
        let mut router = Router::default();
        router.install(a).unwrap();
        router.install(b).unwrap();
        let mut pa = Producer::new(a).unwrap();
        let mut pb = Producer::new(b).unwrap();
        let af = next(&mut pa);
        let bf = next(&mut pb);
        assert_eq!((af.width, af.height), (320, 192));
        assert_eq!((bf.width, bf.height), (192, 320));
        let later_b = next(&mut pb);
        assert!(later_b.pts_us > bf.pts_us);
        let mut out = vec![0; 160 * 100];
        assert!(router.compose(Layout::SideBySide, 160, 100, [Some(af.raster()), Some(later_b.raster())], &mut out));
        assert!(
            out.chunks_exact(160)
                .any(|r| r[..80].iter().any(|p| *p != 0))
        );
        assert!(
            out.chunks_exact(160)
                .any(|r| r[80..].iter().any(|p| *p != 0))
        );
        let rects = Layout::SideBySide.rects(160, 100);
        let down = router.begin(1, rects, 40., 50.).unwrap();
        assert!(touch_report(a.session, down).is_some());
        assert!(touch_report(b.session, down).is_none());
        let replacement = surface(Pane::A, 2);
        let release = router.install(replacement).unwrap().unwrap();
        assert!(!release.down);
        assert!(touch_report(a.session, release).is_some());
        assert!(touch_report(replacement.session, release).is_none());
        assert!(router.compose(Layout::SideBySide, 160, 100, [Some(af.raster()), Some(later_b.raster())], &mut out));
        assert!(
            out.chunks_exact(160)
                .all(|r| r[..80].iter().all(|p| *p == 0))
        );
        assert!(
            out.chunks_exact(160)
                .any(|r| r[80..].iter().any(|p| *p != 0))
        );
        let mut replacement_producer = Producer::new(replacement).unwrap();
        assert_eq!(next(&mut replacement_producer).session, replacement.session);
    }
}
