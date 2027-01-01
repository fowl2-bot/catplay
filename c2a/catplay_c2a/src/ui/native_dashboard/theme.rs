//! Day/night colours for the native UI, driven by the car's `night_mode`.
//!
//! The screens are written in the Night (charcoal) palette. Day recolours the
//! finished render operations, so layout and hit geometry cannot differ between
//! themes. Every Night colour needs a Day entry here; a test enforces it.
//! The logo keeps its charcoal tile, which reads as an app icon on Day.

use catplay_fb::RenderOp;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Theme {
    /// The charcoal palette, also used when the car reports no `night_mode`.
    #[default]
    Night,
    /// Dark text on light grey. Not pure white, to limit glare.
    Day,
}

impl Theme {
    pub fn from_night_mode(night_mode: bool) -> Self {
        if night_mode { Self::Night } else { Self::Day }
    }

    pub fn apply(self, ops: &mut [RenderOp]) {
        if self == Self::Night {
            return;
        }
        for op in ops {
            match op {
                RenderOp::SetBackground { rgba } | RenderOp::FillRect { rgba, .. } => *rgba = day_fill(*rgba),
                // `DrawText` colours are byte-swapped RGB (see `push_text`).
                RenderOp::DrawText { color, .. } => {
                    *color = day_text(color.swap_bytes() | 0xFF).swap_bytes() & 0x00FF_FFFF;
                }
                _ => {}
            }
        }
    }

    /// Keyframe cache names per theme, so a switch never overwrites the other.
    pub fn cache_file_name(self, name: String) -> String {
        match self {
            Self::Night => name,
            Self::Day => format!("day_{name}"),
        }
    }

    pub fn cache_hash(self, hash: String) -> String {
        match self {
            Self::Night => hash,
            Self::Day => format!("day:{hash}"),
        }
    }
}

fn day_fill(rgba: u32) -> u32 {
    match rgba {
        0x0E1112FF => 0xDDE2E5FF, // background
        0x1A1F21FF => 0xF6F8F9FF, // card
        0x214B4BFF => 0x9FDDD2FF, // focused card, Pair, CarPlay viewport
        0x80E3D5FF => 0x00594EFF, // focus stripe, selected preset
        0x2A3236FF => 0xC2CBD0FF, // designer widget cell
        // 0x5A6670FF (Cancel stripe) reads on both; the debug marker stays red.
        other => other,
    }
}

fn day_text(rgba: u32) -> u32 {
    match rgba {
        0xFFFFFFFF => 0x000000FF,
        0xF5F8FCFF => 0x080C0FFF,
        0xE0E7EFFF => 0x141B20FF,
        0xA6B3C2FF => 0x33404AFF, // muted
        0xB5F5ECFF => 0x003B34FF, // value on a focused card
        0x80E3D5FF => 0x00594EFF, // accent text
        0x56616DFF => 0x727D86FF, // disabled
        other => other,
    }
}
