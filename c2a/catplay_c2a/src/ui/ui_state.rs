use super::native_dashboard::presentation::{Tone, View};
use catplay_fb::{Anchor, AssetType, RenderOp, TextAlign, UiRect, Unit};
use std::fmt::{Display, Formatter};

const ASSET_LOGO: &[u8] = include_bytes!("../../assets/logo.jpg");
const ASSET_FONT: &[u8] = include_bytes!("../../assets/Exo2-Light.otf");
const CACHE_VERSION: &str = "ui-v1";

const ASSET_OPS: [RenderOp; 2] = [
    RenderOp::LoadAssetConst {
        id: "logo",
        buf: ASSET_LOGO,
        asset_type: AssetType::Image,
    },
    RenderOp::LoadAssetConst {
        id: "font",
        buf: ASSET_FONT,
        asset_type: AssetType::Font,
    },
];

#[cfg(not(debug_assertions))]
const BG_COLOR: u32 = 0x000055FF;
#[cfg(debug_assertions)]
const BG_COLOR: u32 = 0xFF0000FF;

#[derive(Clone, PartialEq, Eq)]
pub enum UiState {
    Hidden,
    NativeDashboard(View),
    NativePairing { token: u64, device: String, pin: u32 },
    WaitingForConnection,
    Connecting { device: String, ticks: usize },
    Pairing { device: String, pin: String },
}

impl UiState {
    pub fn cache_file_name(&self) -> Option<String> {
        match self {
            UiState::WaitingForConnection => Some("catplay_welcome.h264".to_string()),
            _ => None,
        }
    }

    pub fn cache_hash(&self) -> String {
        format!("{CACHE_VERSION}:{self}")
    }

    pub fn as_ops(&self, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
        if let Self::NativeDashboard(view) = self {
            return dashboard_ops(view, width, height, dpi);
        }
        if let Self::NativePairing { device, pin, .. } = self {
            return native_pairing_ops(device, *pin, width, height, dpi);
        }
        let mut ops = ASSET_OPS.to_vec();
        ops.extend_from_slice(&match self {
            UiState::Hidden => vec![],
            UiState::NativeDashboard(_) | UiState::NativePairing { .. } => unreachable!("handled above"),
            UiState::WaitingForConnection => vec![
                RenderOp::SetBackground { rgba: BG_COLOR },
                RenderOp::BlitAsset {
                    id: "logo".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.5),
                        w: Unit::Dp(300.0),
                        h: Unit::Dp(300.0),
                        anchor: Anchor::Center,
                    },
                },
                RenderOp::DrawText {
                    text: format!("Waiting for connection..."),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.8),
                        w: Unit::Dp(700.0),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: "font".into(),
                    font_size_pt: 30.0,
                    color: 0xFFFFFFFF,
                },
                RenderOp::ReleaseAsset { id: "logo".into() },
                RenderOp::ReleaseFont { id: "font".into() },
            ],

            UiState::Connecting { device, ticks } => vec![
                RenderOp::SetBackground { rgba: BG_COLOR },
                RenderOp::BlitAsset {
                    id: "logo".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.5),
                        w: Unit::Dp(300.0),
                        h: Unit::Dp(300.0),
                        anchor: Anchor::Center,
                    },
                },
                RenderOp::DrawText {
                    text: format!("Connecting to device: {device}{}", ".".repeat(ticks % 3 + 1)),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.8),
                        w: Unit::Dp(700.0),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: "font".into(),
                    font_size_pt: 30.0,
                    color: 0xFFFFFFFF,
                },
                RenderOp::ReleaseAsset { id: "logo".into() },
                RenderOp::ReleaseFont { id: "font".into() },
            ],

            UiState::Pairing { device, pin } => vec![
                RenderOp::SetBackground { rgba: BG_COLOR },
                RenderOp::BlitAsset {
                    id: "logo".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.5),
                        w: Unit::Dp(300.0),
                        h: Unit::Dp(300.0),
                        anchor: Anchor::Center,
                    },
                },
                RenderOp::DrawText {
                    text: format!("Press any key to pair: {device} | {pin}"),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.8),
                        w: Unit::Dp(700.0),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: "font".into(),
                    font_size_pt: 30.0,
                    color: 0xFFFFFFFF,
                },
                RenderOp::ReleaseAsset { id: "logo".into() },
                RenderOp::ReleaseFont { id: "font".into() },
            ],
        });
        ops
    }
}

impl std::fmt::Debug for UiState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hidden => f.write_str("Hidden"),
            Self::WaitingForConnection => f.write_str("WaitingForConnection"),
            Self::NativeDashboard(view) => f.debug_tuple("NativeDashboard").field(view).finish(),
            Self::Connecting { ticks, .. } => f
                .debug_struct("Connecting")
                .field("ticks", ticks)
                .finish_non_exhaustive(),
            Self::Pairing { .. } => f.write_str("Pairing([redacted])"),
            Self::NativePairing { token, .. } => f.debug_tuple("NativePairing").field(token).finish(),
        }
    }
}

impl Display for UiState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NativePairing { token, .. } => write!(f, "NativePairing({token})"),
            _ => write!(f, "{self:?}"),
        }
    }
}

// Use existing framebuffer and encoder; no additional graphics stack or bitmap assets.
// For now the offline renderer uses full display geometry. The runtime adapter must
// supply the negotiated stable area before enabling physical input.
fn dashboard_ops(view: &View, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    use super::native_dashboard::layout::Geometry;
    let mut ops = vec![RenderOp::SetBackground { rgba: 0x101923FF }];
    let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
        return ops;
    };
    let Some(geometry) = Geometry::new(w, h, 0, 0, w, h) else {
        return ops;
    };
    if !dpi.is_finite() || dpi <= 0.0 {
        return ops;
    }
    ops.push(ASSET_OPS[1].clone());
    for line in view.lines.iter().flatten() {
        let Some((x, y, w, h)) = geometry.pixels(line.bounds) else {
            continue;
        };
        let (color, prefix) = match line.tone {
            Tone::Title => (0xF5F8FCFF, ""),
            Tone::Focus => (0x80E3D5FF, "> "),
            Tone::Muted => (0xA6B3C2FF, ""),
            Tone::Normal => (0xE0E7EFFF, ""),
        };
        let text = if line.value.is_empty() {
            format!("{prefix}{}", line.label)
        } else {
            format!("{prefix}{}  |  {}", line.label, line.value)
        };
        // Conservative fit bound for the bundled font; size is also limited by row height.
        let size_px = (h as f32 * 0.45).min(w as f32 / text.chars().count().max(1) as f32);
        if size_px < 1.0 {
            continue;
        }
        ops.push(RenderOp::DrawText {
            text,
            rect: UiRect {
                x: Unit::Px(x as f32),
                y: Unit::Px(y as f32 + h as f32 * 0.65),
                w: Unit::Px(w as f32),
                h: Unit::Px(0.0),
                anchor: Anchor::BaselineLeft,
            },
            align: TextAlign::Left,
            font_id: "font".into(),
            font_size_pt: size_px * 72.0 / dpi,
            color,
        });
    }
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

fn native_pairing_ops(device: &str, pin: u32, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    use super::native_dashboard::{
        controller::PAIR_CONFIRM,
        layout::{Geometry, Rect},
    };
    let mut ops = vec![RenderOp::SetBackground { rgba: 0x101923FF }];
    let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
        return ops;
    };
    let Some(geometry) = Geometry::new(w, h, 0, 0, w, h) else {
        return ops;
    };
    if !dpi.is_finite() || dpi <= 0.0 {
        return ops;
    }
    // Bounded printable name, without control/bidi characters or layout injection.
    let name: String = device
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(32)
        .collect();
    let lines = [
        (
            Rect {
                x: 60,
                y: 60,
                w: 880,
                h: 150,
            },
            "Confirm Bluetooth pairing".to_owned(),
            0xF5F8FCFF,
        ),
        (
            Rect {
                x: 60,
                y: 230,
                w: 880,
                h: 150,
            },
            format!("Device: {}", if name.is_empty() { "Unknown" } else { &name }),
            0xE0E7EFFF,
        ),
        (
            Rect {
                x: 60,
                y: 400,
                w: 880,
                h: 180,
            },
            format!("Match code: {pin:06}"),
            0xF5F8FCFF,
        ),
        (PAIR_CONFIRM, "> Confirm matching code".to_owned(), 0x80E3D5FF),
    ];
    ops.push(ASSET_OPS[1].clone());
    for (bounds, text, color) in lines {
        let Some((x, y, w, h)) = geometry.pixels(bounds) else {
            continue;
        };
        let size_px = (h as f32 * 0.45).min(w as f32 / text.chars().count().max(1) as f32);
        if size_px < 1.0 {
            continue;
        }
        ops.push(RenderOp::DrawText {
            text,
            rect: UiRect {
                x: Unit::Px(x as f32),
                y: Unit::Px(y as f32 + h as f32 * 0.65),
                w: Unit::Px(w as f32),
                h: Unit::Px(0.0),
                anchor: Anchor::BaselineLeft,
            },
            align: TextAlign::Left,
            font_id: "font".into(),
            font_size_pt: size_px * 72.0 / dpi,
            color,
        });
    }
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}
