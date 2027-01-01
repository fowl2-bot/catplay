use super::native_dashboard::{
    controller::{SESSION_MENU_RETURN, SessionButton, SessionMenuView, SessionView},
    presentation::{Tone, View},
};
use catplay_fb::{Anchor, AssetCache, AssetType, DirtyRect, RenderOp, TextAlign, UiRect, Unit};
use std::cell::RefCell;
use std::fmt::{Display, Formatter};

const ASSET_LOGO: &[u8] = include_bytes!("../../assets/logo.png");
const ASSET_FONT: &[u8] = include_bytes!("../../assets/Exo2-Light.otf");
const CACHE_VERSION: &str = "ui-v2";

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

/// Dark charcoal `#0E1112` (RRGGBBAA). The background pixels of `logo.png` are
/// exactly this color, so the logo blends in without a visible box.
const THEME_BG: u32 = 0x0E1112FF;
const CARD_COLOR: u32 = 0x1A1F21FF;

#[cfg(not(debug_assertions))]
const BG_COLOR: u32 = THEME_BG;
#[cfg(debug_assertions)]
const BG_COLOR: u32 = 0xFF0000FF;

#[derive(Clone, PartialEq, Eq)]
pub enum UiState {
    Hidden,
    NativeDashboard(View),
    NativePairing { token: u64, device: String, pin: Option<u32> },
    /// Live phone session paused for the Resume / Back to car choice.
    NativeSessionHome(SessionView),
    /// Native dashboard opened from the session home; idle-only actions are absent.
    NativeSessionDashboard(SessionMenuView),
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
        if let Self::NativeSessionHome(view) = self {
            return session_home_ops(view, width, height, dpi);
        }
        if let Self::NativeSessionDashboard(menu) = self {
            return dashboard_ops_inner(&menu.view, Some(menu.back_focus), width, height, dpi);
        }
        if let Self::NativePairing { device, pin, .. } = self {
            return native_pairing_ops(device, *pin, width, height, dpi);
        }
        if let Self::Pairing { device, pin } = self {
            return pairing_ops(device, pin, width, height, dpi);
        }
        match self {
            UiState::Hidden => ASSET_OPS.to_vec(),
            UiState::NativeDashboard(_)
            | UiState::NativeSessionHome(_)
            | UiState::NativeSessionDashboard(_)
            | UiState::NativePairing { .. }
            | UiState::Pairing { .. } => {
                unreachable!("handled above")
            }
            UiState::WaitingForConnection => status_ops("Waiting for connection...", width, height, dpi),
            UiState::Connecting { device, ticks } => status_ops(
                &format!("Connecting to device: {device}{}", ".".repeat(ticks % 3 + 1)),
                width,
                height,
                dpi,
            ),
        }
    }
}

/// Centered logo with one status line below it (waiting and connecting screens).
fn status_ops(status: &str, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    let mut ops = ASSET_OPS.to_vec();
    ops.push(RenderOp::SetBackground { rgba: BG_COLOR });
    if !dpi.is_finite() || dpi <= 0.0 || width <= 0 || height <= 0 {
        return ops;
    }
    let (w, h) = (width as u32, height as u32);
    let at = |permille: u32| h * permille / 1000;
    let logo = at(620).min(w * 3 / 4);
    ops.push(logo_op(DirtyRect {
        x: (w - logo) / 2,
        y: at(130),
        w: logo,
        h: logo,
    }));
    let rect = DirtyRect {
        x: w / 20,
        y: at(770),
        w: w - 2 * (w / 20),
        h: at(100),
    };
    let size_px = TypeScale::new(width, height).label;
    push_text(&mut ops, status, rect, dpi, 0xFFFFFFFF, size_px, TextAlign::Center);
    ops.push(RenderOp::ReleaseAsset { id: "logo".into() });
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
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
            Self::NativeSessionHome(view) => f.debug_tuple("NativeSessionHome").field(&view.focus).finish(),
            Self::NativeSessionDashboard(menu) => f.debug_tuple("NativeSessionDashboard").field(menu).finish(),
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
    dashboard_ops_inner(view, None, width, height, dpi)
}

/// `session_back` is `Some(focused)` inside a session: the Home footer becomes a
/// "Back to session" button.
fn dashboard_ops_inner(view: &View, session_back: Option<bool>, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    use super::native_dashboard::layout::Geometry;
    let mut ops = vec![RenderOp::SetBackground { rgba: THEME_BG }];
    let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
        return ops;
    };
    let Some(geometry) = Geometry::new(w, h, 0, 0, w, h) else {
        return ops;
    };
    if !dpi.is_finite() || dpi <= 0.0 {
        return ops;
    }
    ops.extend_from_slice(&ASSET_OPS);
    let type_scale = TypeScale::new(width, height);
    for line in view.lines.iter().flatten() {
        if session_back.is_some() && line.tone == Tone::Muted && view.page == super::native_dashboard::menu::Page::Home {
            // The idle footer hint is replaced by the return button below.
            continue;
        }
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
                rgba: if focused { 0x214B4BFF } else { CARD_COLOR },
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
        if line.tone == Tone::Title {
            // Compact logo badge at the right end of the header; the title keeps the rest.
            let side = h.min(w / 4);
            ops.push(logo_op(DirtyRect {
                x: x + w - side,
                y: y + (h - side) / 2,
                w: side,
                h: side,
            }));
            push_text(
                &mut ops,
                line.label,
                DirtyRect {
                    w: content.w.saturating_sub(side),
                    ..content
                },
                dpi,
                color,
                type_scale.title,
                TextAlign::Left,
            );
        } else if line.value.is_empty() {
            push_text(
                &mut ops,
                line.label,
                content,
                dpi,
                color,
                if line.tone == Tone::Muted {
                    type_scale.caption
                } else {
                    type_scale.label
                },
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
                type_scale.label,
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
                type_scale.secondary,
                TextAlign::Right,
            );
        }
    }
    if let Some(focused) = session_back
        && view.page == super::native_dashboard::menu::Page::Home
    {
        push_button(&mut ops, &geometry, SESSION_MENU_RETURN, "Back to session", focused, dpi, type_scale.label);
    }
    // The logo stays cached: releasing it would decode the PNG on every focus move.
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

/// Font sizes in pixels, shared by the dashboard and pairing screens. They follow
/// the screen height (limited by width on narrow screens), never the text length.
struct TypeScale {
    pin: f32,
    title: f32,
    label: f32,
    secondary: f32,
    caption: f32,
}

impl TypeScale {
    fn new(width: i32, height: i32) -> Self {
        let base = (height as f32).min(width as f32 * 0.75);
        Self {
            pin: base * 0.11,
            title: base * 0.095,
            label: base * 0.07,
            secondary: base * 0.056,
            caption: base * 0.048,
        }
    }
}

fn text_width(text: &str, size_px: u32) -> Option<f32> {
    thread_local! {
        static METRICS: RefCell<AssetCache> = RefCell::new(AssetCache::new());
    }
    METRICS.with_borrow_mut(|cache| {
        cache.load_font("font".into(), ASSET_FONT.to_vec()).ok()?;
        let font = cache.load_font_scale("font".into(), size_px).ok()?;
        Some(font.measure_text_width(text))
    })
}

/// Draws one line vertically centered in `rect`, shrinking it only if its measured
/// width at `size_px` would not fit.
fn push_text(ops: &mut Vec<RenderOp>, text: &str, rect: DirtyRect, dpi: f32, color: u32, size_px: f32, align: TextAlign) {
    let mut size_px = size_px.min(rect.h as f32).floor();
    while size_px >= 1.0 && text_width(text, size_px as u32).is_some_and(|w| w > rect.w as f32) {
        size_px -= 1.0;
    }
    if size_px < 1.0 {
        return;
    }
    let x = match align {
        TextAlign::Left => rect.x as f32,
        TextAlign::Center => rect.x as f32 + rect.w as f32 / 2.0,
        TextAlign::Right => (rect.x + rect.w) as f32,
    };
    ops.push(RenderOp::DrawText {
        text: text.to_owned(),
        rect: UiRect {
            x: Unit::Px(x),
            // FontRenderer adds the ascent to this y coordinate, so half the size
            // above the midpoint centers the glyphs in the row.
            y: Unit::Px(rect.y as f32 + (rect.h as f32 - size_px) * 0.5),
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

fn logo_op(rect: DirtyRect) -> RenderOp {
    RenderOp::BlitAsset {
        id: "logo".into(),
        rect: UiRect {
            x: Unit::Px(rect.x as f32),
            y: Unit::Px(rect.y as f32),
            w: Unit::Px(rect.w as f32),
            h: Unit::Px(rect.h as f32),
            anchor: Anchor::TopLeft,
        },
    }
}

fn pairing_ops(device: &str, pin: &str, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    let mut ops = ASSET_OPS.to_vec();
    ops.push(RenderOp::SetBackground { rgba: BG_COLOR });
    if !dpi.is_finite() || dpi <= 0.0 || width <= 0 || height <= 0 {
        return ops;
    }
    let (w, h) = (width as u32, height as u32);
    let at = |permille: u32| h * permille / 1000;
    let logo = at(400).min(w * 2 / 5);
    ops.push(logo_op(DirtyRect {
        x: (w - logo) / 2,
        y: at(70),
        w: logo,
        h: logo,
    }));

    let pin_line = if !pin.is_empty() && pin.chars().all(|c| c.is_ascii_digit()) {
        format!("PIN: {pin}")
    } else {
        pin.to_owned()
    };
    let type_scale = TypeScale::new(width, height);
    let lines = [
        ("Press any key to pair:", at(510), at(80), type_scale.secondary),
        (device, at(600), at(100), type_scale.label),
        (pin_line.as_str(), at(720), at(150), type_scale.pin),
    ];
    for (text, y, line_h, size_px) in lines {
        if text.is_empty() {
            continue;
        }
        let rect = DirtyRect {
            x: w / 20,
            y,
            w: w - 2 * (w / 20),
            h: line_h,
        };
        push_text(&mut ops, text, rect, dpi, 0xFFFFFFFF, size_px, TextAlign::Center);
    }
    ops.push(RenderOp::ReleaseAsset { id: "logo".into() });
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

fn push_button(
    ops: &mut Vec<RenderOp>,
    geometry: &super::native_dashboard::layout::Geometry,
    bounds: super::native_dashboard::layout::Rect,
    text: &str,
    focused: bool,
    dpi: f32,
    size_px: f32,
) {
    let Some((x, y, w, h)) = geometry.pixels(bounds) else {
        return;
    };
    let rect = DirtyRect { x, y, w, h };
    ops.push(RenderOp::FillRect {
        rect,
        rgba: if focused { 0x214B4BFF } else { CARD_COLOR },
    });
    if focused {
        ops.push(RenderOp::FillRect {
            rect: DirtyRect { w: (w / 90).max(2), ..rect },
            rgba: 0x80E3D5FF,
        });
    }
    let pad = (w / 25).max(1);
    push_text(
        ops,
        text,
        DirtyRect { x: x + pad, w: w.saturating_sub(2 * pad), ..rect },
        dpi,
        if focused { 0xF5F8FCFF } else { 0xE0E7EFFF },
        size_px,
        TextAlign::Center,
    );
}

fn session_home_ops(view: &SessionView, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    use super::native_dashboard::layout::{Geometry, Rect};
    let mut ops = vec![RenderOp::SetBackground { rgba: THEME_BG }];
    let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
        return ops;
    };
    let Some(geometry) = Geometry::new(w, h, 0, 0, w, h) else {
        return ops;
    };
    if !dpi.is_finite() || dpi <= 0.0 {
        return ops;
    }
    ops.extend_from_slice(&ASSET_OPS);
    let type_scale = TypeScale::new(width, height);
    if let Some((x, y, w, h)) = geometry.pixels(Rect {
        x: 60,
        y: 40,
        w: 880,
        h: 230,
    }) {
        let side = h.min(w);
        ops.push(logo_op(DirtyRect {
            x: x + (w - side) / 2,
            y,
            w: side,
            h: side,
        }));
    }
    for button in SessionButton::ALL {
        let text = match button {
            SessionButton::Resume => "Resume CarPlay",
            SessionButton::Dashboard => "Dashboard",
            SessionButton::BackToCar => "Back to car",
        };
        push_button(&mut ops, &geometry, button.bounds(), text, view.focus == button, dpi, type_scale.label);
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
    let mut ops = vec![RenderOp::SetBackground { rgba: THEME_BG }];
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
    let type_scale = TypeScale::new(width, height);
    let code_size = if pin.is_some() { type_scale.pin } else { type_scale.secondary };
    let lines = [
        (
            Rect {
                x: 60,
                y: 290,
                w: 880,
                h: 120,
            },
            title,
            0xF5F8FCFF,
            type_scale.title,
        ),
        (
            Rect {
                x: 60,
                y: 420,
                w: 880,
                h: 80,
            },
            format!("Device: {}", if name.is_empty() { "Unknown" } else { &name }),
            0xA6B3C2FF,
            type_scale.secondary,
        ),
        (
            Rect {
                x: 60,
                y: 510,
                w: 880,
                h: 140,
            },
            detail,
            0xF5F8FCFF,
            code_size,
        ),
        (PAIR_CONFIRM, action, 0x80E3D5FF, type_scale.label),
    ];
    ops.extend_from_slice(&ASSET_OPS);
    if let Some((x, y, w, h)) = geometry.pixels(Rect {
        x: 60,
        y: 40,
        w: 880,
        h: 230,
    }) {
        let side = h.min(w);
        ops.push(logo_op(DirtyRect {
            x: x + (w - side) / 2,
            y,
            w: side,
            h: side,
        }));
    }
    for (bounds, text, color, size_px) in lines {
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
            size_px,
            TextAlign::Center,
        );
    }
    ops.push(RenderOp::ReleaseAsset { id: "logo".into() });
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
            assert_eq!(
                texts,
                ["Press any key to pair:", "iPhone van Bas with a long device name", "PIN: 459608"]
            );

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
                    CARD_COLOR.to_be_bytes()
                };
                assert_eq!(at(x, y + rh / 2), &color);
                assert_eq!(at(x + rw, y + rh / 2), &THEME_BG.to_be_bytes());
            }
        }
    }

    const SIZES: [(i32, i32); 4] = [(320, 240), (800, 480), (1280, 720), (1920, 720)];

    /// Pixel bounds `(left, top, right, bottom)` of one logo or text op drawn alone.
    fn ink(op: &RenderOp, w: i32, h: i32) -> (usize, usize, usize, usize) {
        let mut ops = ASSET_OPS.to_vec();
        ops.push(RenderOp::SetBackground { rgba: THEME_BG });
        let mut r = Renderer::new(w, h, 160.0);
        r.execute(&ops).unwrap();
        let before = r.framebuffer().rgba_u32().to_vec();
        r.execute(std::slice::from_ref(op)).unwrap();
        let (mut l, mut t, mut right, mut b) = (usize::MAX, usize::MAX, 0, 0);
        for (i, (old, new)) in before.iter().zip(r.framebuffer().rgba_u32()).enumerate() {
            if old != new {
                let (x, y) = (i % w as usize, i / w as usize);
                (l, t, right, b) = (l.min(x), t.min(y), right.max(x + 1), b.max(y + 1));
            }
        }
        assert!(right > l, "op drew nothing on {w}x{h}: {op:?}");
        (l, t, right, b)
    }

    /// Every logo and text op stays inside the screen and overlaps no other one.
    fn assert_layout(state: &UiState, w: i32, h: i32) {
        let boxes: Vec<_> = state
            .as_ops(w, h, 160.0)
            .iter()
            .filter(|op| matches!(op, RenderOp::BlitAsset { .. } | RenderOp::DrawText { .. }))
            .map(|op| ink(op, w, h))
            .collect();
        for (i, a) in boxes.iter().enumerate() {
            assert!(
                a.0 > 0 && a.1 > 0 && a.2 < w as usize && a.3 < h as usize,
                "{state:?} {w}x{h}: clipped {a:?}"
            );
            for b in &boxes[i + 1..] {
                assert!(
                    a.2 <= b.0 || b.2 <= a.0 || a.3 <= b.1 || b.3 <= a.1,
                    "{state:?} {w}x{h}: overlap {a:?} {b:?}"
                );
            }
        }
    }

    fn logo_count(ops: &[RenderOp]) -> usize {
        ops.iter()
            .filter(|op| matches!(op, RenderOp::BlitAsset { id, .. } if id == "logo"))
            .count()
    }

    #[test]
    fn native_pairing_shows_logo_within_bounds() {
        for (w, h) in SIZES {
            for pin in [Some(123456), None] {
                for device in ["Demo phone", &"W".repeat(64), ""] {
                    let state = UiState::NativePairing {
                        token: 1,
                        device: device.into(),
                        pin,
                    };
                    assert_eq!(logo_count(&state.as_ops(w, h, 160.0)), 1);
                    assert_layout(&state, w, h);
                }
            }
        }
    }

    #[test]
    fn dashboard_and_pairing_layouts_stay_within_bounds() {
        use super::super::native_dashboard::presentation::{Availability, PhoneState};
        let status = Status {
            phone: PhoneState::Disconnected,
            bluetooth: Availability::Unavailable,
            wifi: Availability::Unavailable,
            projection: Availability::Unavailable,
            vehicle_data: Availability::Unavailable,
            kernel_pairing_window: Some(true),
        };
        for (w, h) in SIZES {
            for page in [Page::Home, Page::Connections, Page::Diagnostics, Page::About] {
                let state = UiState::NativeDashboard(View::new(page, 1, status));
                assert_eq!(logo_count(&state.as_ops(w, h, 160.0)), 1);
                assert_layout(&state, w, h);
            }
            let state = UiState::Pairing {
                device: "iPhone van Bas with a long device name".into(),
                pin: "459608".into(),
            };
            assert_layout(&state, w, h);
        }
    }

    #[test]
    fn theme_is_dark_charcoal() {
        assert_eq!(THEME_BG.to_be_bytes(), [0x0E, 0x11, 0x12, 0xFF]);
        // Debug builds keep their red marker; release builds use the theme.
        #[cfg(not(debug_assertions))]
        assert_eq!(BG_COLOR, THEME_BG);
    }

    #[test]
    fn logo_border_matches_theme_background() {
        let mut ops = ASSET_OPS.to_vec();
        ops.push(logo_op(DirtyRect {
            x: 0,
            y: 0,
            w: 512,
            h: 512,
        }));
        let mut r = Renderer::new(512, 512, 160.0);
        r.execute(&ops).unwrap();
        let pixels = r.framebuffer().rgba();
        for y in 0..512 {
            for x in 0..512 {
                if x < 16 || y < 16 || x >= 496 || y >= 496 {
                    let i = (y * 512 + x) * 4;
                    assert_eq!(pixels[i..i + 4], THEME_BG.to_be_bytes(), "logo box visible at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn waiting_and_connecting_layouts_do_not_clip_or_overlap() {
        let states = [
            UiState::WaitingForConnection,
            UiState::Connecting {
                device: "W".repeat(64),
                ticks: 2,
            },
        ];
        for (w, h) in SIZES {
            for state in &states {
                let ops = state.as_ops(w, h, 160.0);
                assert_eq!(logo_count(&ops), 1);
                assert_layout(state, w, h);
                // The logo's whole box, not just its ink, stays clear of the text.
                let logo = ops.iter().find_map(|op| match op {
                    RenderOp::BlitAsset {
                        rect:
                            UiRect {
                                y: Unit::Px(y),
                                h: Unit::Px(side),
                                ..
                            },
                        ..
                    } => Some(y + side),
                    _ => None,
                });
                let text = ops
                    .iter()
                    .find(|op| matches!(op, RenderOp::DrawText { .. }));
                assert!(ink(text.unwrap(), w, h).1 as f32 >= logo.unwrap(), "{state:?} {w}x{h}");
            }
        }
    }
}
