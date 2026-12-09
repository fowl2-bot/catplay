use std::time::Duration;

use crate::video::AvccConfig;

/// Active video view rectangle reported in-band by the screen-stream VideoConfig
/// (opcode 1) header params[3] (origin) and params[4] (size). When present, this
/// describes the active crop/view area within the coded stream; coded width/height
/// may remain unchanged across a view-area transition (issue #629 C10).
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct VideoViewRect {
    pub origin_x: u32,
    pub origin_y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, PartialEq, Clone)]
pub struct AvccConfigExtended {
    pub hevc: bool,
    pub avcc: AvccConfig,
    pub video_latency: Duration,
    pub width: u32,
    pub height: u32,
    pub respect_timestamps: bool,
    /// Optional in-band active view/crop rectangle from VideoConfig params[3]/[4].
    /// `None` when the stream did not carry a view rect.
    pub view_rect: Option<VideoViewRect>,
}

impl AvccConfigExtended {
    /// Codec-relevant equality. The in-band view rectangle is deliberately
    /// excluded: a view-area transition changes only the crop while the coded
    /// stream and decoder configuration stay valid, so it must not be treated
    /// as a new video epoch (no decoder reset, generation bump or touch drop).
    pub fn same_codec(&self, other: &Self) -> bool {
        self.hevc == other.hevc
            && self.avcc == other.avcc
            && self.video_latency == other.video_latency
            && self.width == other.width
            && self.height == other.height
            && self.respect_timestamps == other.respect_timestamps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::AvccConfig;

    fn config() -> AvccConfigExtended {
        AvccConfigExtended {
            hevc: false,
            avcc: AvccConfig {
                nal_size_len: 4,
                sps_pps: vec![0x67, 0x42, 0x00, 0x1e],
            },
            video_latency: Duration::from_millis(10),
            width: 1920,
            height: 720,
            respect_timestamps: false,
            view_rect: None,
        }
    }

    #[test]
    fn view_rect_change_is_not_a_codec_change() {
        let base = config();
        let mut cropped = base.clone();
        cropped.view_rect = Some(VideoViewRect {
            origin_x: 0,
            origin_y: 0,
            width: 1200,
            height: 720,
        });
        assert_ne!(base, cropped, "the full config still differs");
        assert!(base.same_codec(&cropped), "a view-area transition keeps the codec epoch");
        assert!(cropped.same_codec(&base));
    }

    #[test]
    fn coded_geometry_or_parameter_set_change_is_a_codec_change() {
        let base = config();
        let mut resized = base.clone();
        resized.width = 1280;
        assert!(!base.same_codec(&resized));
        let mut new_sps = base.clone();
        new_sps.avcc.sps_pps.push(0x68);
        assert!(!base.same_codec(&new_sps));
        let mut hevc = base.clone();
        hevc.hevc = true;
        assert!(!base.same_codec(&hevc));
    }
}
