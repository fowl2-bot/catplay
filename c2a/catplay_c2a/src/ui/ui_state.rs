use super::native_dashboard::presentation::{Tone, View};
use catplay_fb::{Anchor, AssetType, DirtyRect, RenderOp, TextAlign, UiRect, Unit};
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
    NativePairing { token: u64, device: String, pin: Option<u32> },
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
        if let Self::Pairing { device, pin } = self {
            return pairing_ops(device, pin, width, height, dpi);
        }
        let mut ops = ASSET_OPS.to_vec();
        ops.extend_from_slice(&match self {
            UiState::Hidden => vec![],
            UiState::NativeDashboard(_) | UiState::NativePairing { .. } | UiState::Pairing { .. } => {
                unreachable!("handled above")
            }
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
        let rect = DirtyRect { x, y, w, h };
        let pad = (w / 25).max(1);
        let focused = line.tone == Tone::Focus;
        let card = matches!(line.tone, Tone::Normal | Tone::Focus);
        if card {
            ops.push(RenderOp::FillRect {
                rect,
                rgba: if focused { 0x214B4BFF } else { 0x1C2937FF },
            });
            if focused {
                ops.push(RenderOp::FillRect {
                    rect: DirtyRect {
                        x,
                        y,
                        w: (w / 90).max(2),
                        h,
                    },
                    rgba: 0x80E3D5FF,
                });
            }
        }
        let color = match line.tone {
            Tone::Title | Tone::Focus => 0xF5F8FCFF,
            Tone::Normal => 0xE0E7EFFF,
            Tone::Muted => 0xA6B3C2FF,
        };
        let content = DirtyRect {
            x: x + pad,
            y,
            w: w.saturating_sub(2 * pad),
            h,
        };
        if line.value.is_empty() {
            push_text(
                &mut ops,
                line.label,
                content,
                dpi,
                color,
                if line.tone == Tone::Title { 0.65 } else { 0.46 },
                TextAlign::Left,
            );
        } else {
            // Separate label and value columns; no string concatenation or overlap.
            let label_w = content.w * 55 / 100;
            let gap = content.w / 25;
            push_text(
                &mut ops,
                line.label,
                DirtyRect { w: label_w, ..content },
                dpi,
                color,
                0.46,
                TextAlign::Left,
            );
            push_text(
                &mut ops,
                line.value,
                DirtyRect {
                    x: content.x + label_w + gap,
                    w: content.w - label_w - gap,
                    ..content
                },
                dpi,
                if focused { 0xB5F5ECFF } else { 0xA6B3C2FF },
                0.36,
                TextAlign::Right,
            );
        }
    }
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

fn push_text(ops: &mut Vec<RenderOp>, text: &str, rect: DirtyRect, dpi: f32, color: u32, scale: f32, align: TextAlign) {
    let size_px = (rect.h as f32 * scale).min(rect.w as f32 / text.chars().count().max(1) as f32);
    if size_px < 1.0 {
        return;
    }
    // FontRenderer adds ascent to its supplied y coordinate. Account for
    // that offset when centering glyphs within the row, rather than placing
    // the nominal baseline below the midpoint.
    let x = if align == TextAlign::Right { rect.x + rect.w } else { rect.x };
    ops.push(RenderOp::DrawText {
        text: text.to_owned(),
        rect: UiRect {
            x: Unit::Px(x as f32),
            y: Unit::Px(rect.y as f32 + rect.h as f32 * 0.5 - size_px * 0.4),
            w: Unit::Px(0.0),
            h: Unit::Px(0.0),
            anchor: Anchor::BaselineLeft,
        },
        align,
        font_id: "font".into(),
        font_size_pt: size_px * 72.0 / dpi,
        // The legacy glyph blender consumes the low RGB bytes in framebuffer
        // byte order, not RRGGBBAA as documented on DrawText.
        color: color.swap_bytes() & 0x00FF_FFFF,
    });
}

fn pairing_ops(device: &str, pin: &str, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    let mut ops = ASSET_OPS.to_vec();
    ops.push(RenderOp::SetBackground { rgba: BG_COLOR });
    if !dpi.is_finite() || dpi <= 0.0 || width <= 0 || height <= 0 {
        return ops;
    }
    let (w, h) = (width as f32, height as f32);
    let logo = (h * 0.38).min(w * 0.38);
    ops.push(RenderOp::BlitAsset {
        id: "logo".into(),
        rect: UiRect {
            x: Unit::Px(w * 0.5),
            y: Unit::Px(h * 0.29),
            w: Unit::Px(logo),
            h: Unit::Px(logo),
            anchor: Anchor::Center,
        },
    });

    let pin_line = if !pin.is_empty() && pin.chars().all(|c| c.is_ascii_digit()) {
        format!("PIN: {pin}")
    } else {
        pin.to_owned()
    };
    let lines = ["Press any key to pair:", device, pin_line.as_str()];
    let px = (h * 0.074).clamp(12.0, 64.0);
    let font_size_pt = px * 72.0 / dpi;
    let line_step = h * 0.108;
    let first_y = h * 0.63;
    for (index, text) in lines.into_iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        ops.push(RenderOp::DrawText {
            text: text.to_owned(),
            rect: UiRect {
                x: Unit::Px(w * 0.5),
                y: Unit::Px(first_y + line_step * index as f32),
                w: Unit::Px(w * 0.9),
                h: Unit::Px(0.0),
                anchor: Anchor::BaselineCenter,
            },
            align: TextAlign::Center,
            font_id: "font".into(),
            font_size_pt,
            color: 0xFFFFFFFF,
        });
    }
    ops.push(RenderOp::ReleaseAsset { id: "logo".into() });
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

fn native_pairing_ops(device: &str, pin: Option<u32>, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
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
    let (title, detail, action) = if let Some(pin) = pin {
        (
            "Confirm Bluetooth pairing".to_owned(),
            format!("Match code: {pin:06}"),
            "> Confirm matching code".to_owned(),
        )
    } else {
        (
            "Lab Just Works pairing".to_owned(),
            "No numeric code; no MITM protection".to_owned(),
            "> Accept this pairing request".to_owned(),
        )
    };
    let lines = [
        (
            Rect { x: 60, y: 60, w: 880, h: 150 },
            title,
            0xF5F8FCFF,
        ),
        (
            Rect { x: 60, y: 230, w: 880, h: 150 },
            format!("Device: {}", if name.is_empty() { "Unknown" } else { &name }),
            0xE0E7EFFF,
        ),
        (
            Rect { x: 60, y: 400, w: 880, h: 180 },
            detail,
            0xF5F8FCFF,
        ),
        (PAIR_CONFIRM, action, 0x80E3D5FF),
    ];
    ops.push(ASSET_OPS[1].clone());
    for (bounds, text, color) in lines {
        let Some((x, y, w, h)) = geometry.pixels(bounds) else {
            continue;
        };
        let rect = DirtyRect { x, y, w, h };
        if bounds == PAIR_CONFIRM {
            ops.push(RenderOp::FillRect { rect, rgba: 0x214B4BFF });
            ops.push(RenderOp::FillRect {
                rect: DirtyRect {
                    w: (w / 90).max(2),
                    ..rect
                },
                rgba: 0x80E3D5FF,
            });
        }
        let pad = (w / 25).max(1);
        push_text(
            &mut ops,
            &text,
            DirtyRect {
                x: x + pad,
                w: w.saturating_sub(2 * pad),
                ..rect
            },
            dpi,
            color,
            0.5,
            TextAlign::Left,
        );
    }
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

#[cfg(test)]
mod native_dashboard_visual_tests {
    use super::super::native_dashboard::{
        layout::{Geometry, ROWS},
        menu::Page,
        presentation::Status,
    };
    use super::*;
    use catplay_fb::{Canvas, Renderer};

    #[test]
    fn native_dashboard_fill_rect_clips_at_surface_edges() {
        let mut r = Renderer::new(4, 3, 160.0);
        r.execute(&[
            RenderOp::SetBackground { rgba: 0x101923FF },
            RenderOp::FillRect {
                rect: DirtyRect {
                    x: 2,
                    y: 1,
                    w: u32::MAX,
                    h: u32::MAX,
                },
                rgba: 0x80E3D5FF,
            },
            RenderOp::FillRect {
                rect: DirtyRect {
                    x: u32::MAX,
                    y: 0,
                    w: 2,
                    h: 2,
                },
                rgba: 0xFFFFFFFF,
            },
        ])
        .unwrap();
        let pixels = r.framebuffer().rgba();
        for y in 0..3 {
            for x in 0..4 {
                let expected = if x >= 2 && y >= 1 {
                    [0x80, 0xE3, 0xD5, 0xFF]
                } else {
                    [0x10, 0x19, 0x23, 0xFF]
                };
                let i = (y * 4 + x) * 4;
                assert_eq!(&pixels[i..i + 4], &expected);
            }
        }
    }
    #[test]
    fn pairing_prompt_wraps_and_stays_on_screen() {
        let state = UiState::Pairing {
            device: "iPhone van Bas with a long device name".into(),
            pin: "459608".into(),
        };
        for (w, h, dpi) in [(800, 480, 160.0), (320, 240, 160.0), (1920, 720, 168.0)] {
            let ops = state.as_ops(w, h, dpi);
            let texts: Vec<String> = ops
                .iter()
                .filter_map(|op| match op {
                    RenderOp::DrawText { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(texts, ["Press any key to pair:", "iPhone van Bas with a long device name", "PIN: 459608"]);

            let mut renderer = Renderer::new(w, h, dpi);
            renderer.execute(&ops).unwrap();
            let fb = renderer.framebuffer();
            let bg = fb.rgba_u32()[0];
            let width = fb.width as usize;
            for y in 0..fb.height as usize {
                assert_eq!(fb.rgba_u32()[y * width], bg, "left edge clipped at y={y} on {w}x{h}");
                assert_eq!(fb.rgba_u32()[y * width + width - 1], bg, "right edge clipped at y={y} on {w}x{h}");
            }
        }
    }
    #[test]
    fn native_dashboard_cards_match_shared_hit_geometry() {
        for (w, h) in [(320, 240), (800, 480), (1280, 720), (1920, 720)] {
            let mut r = Renderer::new(w, h, 160.0);
            let state = UiState::NativeDashboard(View::new(Page::Home, 1, Status::default()));
            r.execute(&state.as_ops(w, h, 160.0)).unwrap();
            let g = Geometry::new(w as u32, h as u32, 0, 0, w as u32, h as u32).unwrap();
            let pixels = r.framebuffer().rgba();
            let at = |x: u32, y: u32| {
                let i = ((y * w as u32 + x) * 4) as usize;
                &pixels[i..i + 4]
            };
            for (i, row) in ROWS.iter().enumerate() {
                let (x, y, rw, rh) = g.pixels(*row).unwrap();
                let color = if i == 1 {
                    [0x80, 0xE3, 0xD5, 0xFF]
                } else {
                    [0x1C, 0x29, 0x37, 0xFF]
                };
                assert_eq!(at(x, y + rh / 2), &color);
                assert_eq!(at(x + rw, y + rh / 2), &[0x10, 0x19, 0x23, 0xFF]);
            }
        }
    }
}
