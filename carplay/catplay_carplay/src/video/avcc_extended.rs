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
