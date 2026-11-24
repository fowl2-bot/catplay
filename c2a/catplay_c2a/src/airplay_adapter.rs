//! Conversion to the existing car-facing frame abstraction. This is not a
//! transmitter or a grant to display. No runtime call sites are enabled.
use crate::airplay::{Error, TimedFrame};
use bytes::{Bytes, BytesMut};
use catplay_carplay::video::{AvccConfig, AvccConfigExtended, EncodedVideoFrame};
use std::time::Duration;

/// Must come from the negotiated head-unit capability policy, not an
/// assumption that all H.264 profiles and dimensions are interchangeable.
#[derive(Debug, Clone, Copy)]
pub struct H264Capabilities {
    pub max_width: u32,
    pub max_height: u32,
    pub max_level: u8,
    pub baseline: bool,
    pub main: bool,
    pub high: bool,
}

/// Preserve the source generation across conversion. The screen owner must
/// check it again at enqueue, serialization and actual transport write.
pub struct PreparedFrame {
    pub epoch: u64,
    pub frame: EncodedVideoFrame,
}

pub fn prepare_video(incoming: TimedFrame, capabilities: H264Capabilities, video_latency: Duration) -> Result<PreparedFrame, Error> {
    let config = incoming.frame.configuration();
    let (width, height) = (config.width(), config.height());
    let supported = match config.profile() {
        66 => capabilities.baseline,
        77 => capabilities.main,
        100 => capabilities.high,
        _ => false,
    };
    if !supported || width > capabilities.max_width || height > capabilities.max_height || config.level() > capabilities.max_level {
        return Err(Error::Unsupported);
    }
    let config = AvccConfigExtended {
        hevc: false,
        avcc: AvccConfig {
            nal_size_len: 4,
            sps_pps: config.annex_b().to_vec(),
        },
        video_latency,
        width,
        height,
        respect_timestamps: true,
    };
    let keyframe = incoming.frame.is_keyframe();
    // The Vec is uniquely owned; Bytes -> BytesMut normally transfers the
    // allocation without copying. The fallback preserves correctness.
    let data = Bytes::from(incoming.frame.into_annex_b())
        .try_into_mut()
        .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
    Ok(PreparedFrame {
        epoch: incoming.epoch,
        frame: EncodedVideoFrame {
            pts: incoming.pts.into(),
            width,
            height,
            data,
            config: Some(config),
            nal_offsets: None,
            is_keyframe: Some(keyframe),
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::{Limits, StreamId, VideoIngress};
    use std::time::Instant;

    fn packet(seq: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![128, 224];
        p.extend(seq.to_be_bytes());
        p.extend(timestamp.to_be_bytes());
        p.extend(42u32.to_be_bytes());
        p.extend(payload);
        p
    }
    fn picture() -> TimedFrame {
        let data = include_bytes!("../../../experiments/airplay/sample.h264");
        let mut indices: Vec<_> = data
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == [0, 0, 0, 1]).then_some(i))
            .collect();
        indices.push(data.len());
        let mut stap = vec![0x78];
        for pair in indices.windows(2) {
            let nal = &data[pair[0] + 4..pair[1]];
            if matches!(nal[0] & 31, 7 | 8 | 5) {
                stap.extend((nal.len() as u16).to_be_bytes());
                stap.extend(nal);
            }
        }
        let now = Instant::now();
        let mut i = VideoIngress::new(
            17,
            StreamId::new(42, 96).unwrap(),
            Limits::default(),
            Duration::from_millis(75),
            Duration::from_millis(500),
        )
        .unwrap();
        i.push(17, &packet(0, 0, &[0x41, 1]), now).unwrap();
        i.push(17, &packet(1, 3000, &stap), now).unwrap().unwrap()
    }
    fn caps() -> H264Capabilities {
        H264Capabilities {
            max_width: 320,
            max_height: 240,
            max_level: 30,
            baseline: true,
            main: false,
            high: false,
        }
    }

    #[test]
    fn constructs_real_carplay_frame_without_foreign_headers() {
        let incoming = picture();
        let pts = incoming.pts;
        let expected = incoming.frame.annex_b().to_vec();
        let out = prepare_video(incoming, caps(), Duration::from_millis(75)).unwrap();
        assert_eq!(out.epoch, 17);
        assert_eq!(out.frame.pts.0, pts);
        assert_eq!((out.frame.width, out.frame.height), (320, 240));
        assert_eq!(&out.frame.data[..], &expected);
        assert!(out.frame.is_known_keyframe());
        assert!(out.frame.header_buf.is_empty() && out.frame.chacha_tag_buf.is_empty());
        let cfg = out.frame.config.unwrap();
        assert!(!cfg.hevc);
        assert_eq!(cfg.avcc.nal_size_len, 4);
        assert_eq!(cfg.avcc.sps_pps[4] & 31, 7);
        assert!(catplay_carplay::video::avcc_config_serialize(&cfg.avcc).is_some());
    }
    #[test]
    fn refuses_capability_mismatch() {
        let mut c = caps();
        c.max_width = 319;
        assert!(matches!(prepare_video(picture(), c, Duration::ZERO), Err(Error::Unsupported)));
        let mut c = caps();
        c.baseline = false;
        assert!(matches!(prepare_video(picture(), c, Duration::ZERO), Err(Error::Unsupported)));
        let mut c = caps();
        c.max_level = 29;
        assert!(matches!(prepare_video(picture(), c, Duration::ZERO), Err(Error::Unsupported)));
    }
}
