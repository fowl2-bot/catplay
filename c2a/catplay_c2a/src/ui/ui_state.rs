use super::native_dashboard::{
    controller::{SETUP_BACK, SessionButton, SessionView},
    designer::{self, DesignerView},
    menu::Page,
    phones::PhonesView,
    presentation::{Status, Tone, View},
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

/// Red marks unfinished debug screens. Pairing screens always use the theme so
/// debug captures show what ships.
#[cfg(not(debug_assertions))]
const BG_COLOR: u32 = THEME_BG;
#[cfg(debug_assertions)]
const BG_COLOR: u32 = 0xFF0000FF;

#[derive(Clone, PartialEq, Eq)]
pub enum UiState {
    Hidden,
    NativeDashboard(View),
    NativePairing { token: u64, device: String, pin: Option<u32> },
    /// The car side confirmed pairing. The phone still has to finish setup.
    NativePairingSetup { device: String },
    /// Live phone session paused for the Resume / Back to car choice.
    NativeSessionHome(SessionView),
    /// Native dashboard opened from the session home; idle-only actions are absent.
    NativeSessionPage(View),
    /// Phone picker, reachable idle and in a session.
    NativePhones(PhonesView),
    /// Opt-in idle split layout designer; a schematic only, no live resizing.
    NativeLayoutDesigner(DesignerView),
    WaitingForConnection,
    Connecting { device: String, ticks: usize },
    /// Fallback prompt. `car_confirms` is true only when a key press on the car can accept.
    Pairing { device: String, pin: String, car_confirms: bool },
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

    /// Whether the split-screen widget strip may be painted over this screen.
    ///
    /// Full-screen modal and interactive views (pairing PIN, dashboard menu,
    /// phone picker, session pages and the layout designer) lay out and
    /// hit-test against the full display, so the strip would cover their
    /// controls. Only the non-interactive status screens allow it.
    pub fn allows_split_widget_strip(&self) -> bool {
        matches!(self, UiState::WaitingForConnection | UiState::Connecting { .. })
    }

    pub fn as_ops(&self, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
        if let Self::NativeDashboard(view) = self {
            return dashboard_ops(view, width, height, dpi);
        }
        if let Self::NativeSessionHome(view) = self {
            return session_home_ops(view, width, height, dpi);
        }
        if let Self::NativeSessionPage(view) = self {
            return dashboard_ops(view, width, height, dpi);
        }
        if let Self::NativeLayoutDesigner(view) = self {
            return layout_designer_ops(view, width, height, dpi);
        }
        if let Self::NativePhones(view) = self {
            return phone_picker_ops(view, width, height, dpi);
        }
        if let Self::NativePairing { device, pin, .. } = self {
            return native_pairing_ops(device, *pin, width, height, dpi);
        }
        if let Self::NativePairingSetup { device } = self {
            return native_pairing_setup_ops(device, width, height, dpi);
        }
        if let Self::Pairing { device, pin, car_confirms } = self {
            return pairing_ops(device, pin, *car_confirms, width, height, dpi);
        }
        match self {
            UiState::Hidden => ASSET_OPS.to_vec(),
            UiState::NativeDashboard(_)
            | UiState::NativeSessionHome(_)
            | UiState::NativeSessionPage(_)
            | UiState::NativePhones(_)
            | UiState::NativeLayoutDesigner(_)
            | UiState::NativePairing { .. }
            | UiState::NativePairingSetup { .. }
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
            Self::NativePairingSetup { .. } => f.write_str("NativePairingSetup"),
            Self::NativeSessionHome(view) => f.debug_tuple("NativeSessionHome").field(&view.focus).finish(),
            Self::NativeSessionPage(view) => f.debug_tuple("NativeSessionPage").field(view).finish(),
            Self::NativePhones(view) => f.debug_tuple("NativePhones").field(view).finish(),
            Self::NativeLayoutDesigner(view) => f.debug_tuple("NativeLayoutDesigner").field(view).finish(),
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
        draw_line(&mut ops, &geometry, line.bounds, line.label, line.value, line.tone, dpi, &type_scale);
    }
    // The logo stays cached: releasing it would decode the PNG on every focus move.
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

/// The phone picker. Names come from the paired phones, so this state is never
/// logged except through the redacted `PhonesView` Debug.
fn phone_picker_ops(view: &PhonesView, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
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
    for line in &view.lines {
        draw_line(&mut ops, &geometry, line.bounds, &line.label, &line.value, line.tone, dpi, &type_scale);
    }
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

/// The layout designer: a miniature of the head unit display to scale, the
/// pixel sizes it would produce and the buttons that change it.
fn layout_designer_ops(view: &DesignerView, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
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
    let text = |ops: &mut Vec<RenderOp>, value: &str, bounds, color, size, align| {
        if let Some((x, y, w, h)) = geometry.pixels(bounds) {
            push_text(ops, value, DirtyRect { x, y, w, h }, dpi, color, size, align);
        }
    };
    text(&mut ops, "Layout designer", designer::HEADER, 0xF5F8FCFF, type_scale.label, TextAlign::Left);
    text(
        &mut ops,
        "Preview only - video unchanged",
        designer::NOTICE,
        0xA6B3C2FF,
        type_scale.caption,
        TextAlign::Right,
    );

    let carplay = view.layout.carplay_rect();
    let mut summary = format!("{} - CarPlay {}x{}", view.preset.name(), carplay.width, carplay.height);
    if let Some(strip) = view.layout.strip_rect() {
        summary.push_str(&format!(" - Widgets {}x{}", strip.width, strip.height));
    }
    text(&mut ops, &summary, designer::SUMMARY, 0xE0E7EFFF, type_scale.secondary, TextAlign::Center);
    schematic_ops(&mut ops, view, &geometry, dpi, &type_scale);

    for (i, (bounds, label, action)) in designer::BUTTONS.iter().enumerate() {
        let focused = view.focus == i;
        let selected = matches!(action, catplay_fb::layout_designer::Action::Preset(p) if *p == view.preset);
        if view.enabled[i] || selected {
            push_button(&mut ops, &geometry, *bounds, label, focused, dpi, type_scale.caption);
            // The active preset is underlined, independent of knob focus.
            if selected && let Some((x, y, w, h)) = geometry.pixels(*bounds) {
                let line = (h / 10).max(2);
                ops.push(RenderOp::FillRect {
                    rect: DirtyRect { x, y: y + h - line, w, h: line },
                    rgba: 0x80E3D5FF,
                });
            }
        } else if let Some((x, y, w, h)) = geometry.pixels(*bounds) {
            // Unavailable: no card, dim label.
            let pad = (w / 25).max(1);
            let content = DirtyRect { x: x + pad, y, w: w.saturating_sub(2 * pad), h };
            push_text(&mut ops, label, content, dpi, 0x56616DFF, type_scale.caption, TextAlign::Center);
        }
    }
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

/// The display miniature: the CarPlay viewport and each widget cell, scaled by
/// the same factor on both axes and centered in the preview area.
fn schematic_ops(
    ops: &mut Vec<RenderOp>,
    view: &DesignerView,
    geometry: &super::native_dashboard::layout::Geometry,
    dpi: f32,
    type_scale: &TypeScale,
) {
    let Some((ax, ay, aw, ah)) = geometry.pixels(designer::PREVIEW) else {
        return;
    };
    let (dw, dh) = view.display;
    if dw == 0 || dh == 0 {
        return;
    }
    let scale = (aw as f64 / dw as f64).min(ah as f64 / dh as f64);
    let (pw, ph) = ((dw as f64 * scale) as u32, (dh as f64 * scale) as u32);
    let (ox, oy) = (ax + (aw - pw) / 2, ay + (ah - ph) / 2);
    // Scaling both edges keeps neighbours touching without gaps or overlap.
    let map = |x: u32, y: u32, w: u32, h: u32| {
        let px = |n: u32, d: u32, size: u32| (u64::from(n) * u64::from(size) / u64::from(d)) as u32;
        let (left, top) = (px(x, dw, pw), px(y, dh, ph));
        DirtyRect {
            x: ox + left,
            y: oy + top,
            w: px(x + w, dw, pw) - left,
            h: px(y + h, dh, ph) - top,
        }
    };
    let c = view.layout.carplay_rect();
    let viewport = map(c.x, c.y, c.width, c.height);
    ops.push(RenderOp::FillRect { rect: viewport, rgba: 0x214B4BFF });
    let half = viewport.h / 2;
    let upper = DirtyRect { y: viewport.y + half / 2, h: half / 2, ..viewport };
    let lower = DirtyRect { y: viewport.y + half, h: half / 2, ..viewport };
    push_text(ops, "CarPlay", upper, dpi, 0xF5F8FCFF, type_scale.label, TextAlign::Center);
    let size = format!("{}x{}", c.width, c.height);
    push_text(ops, &size, lower, dpi, 0xB5F5ECFF, type_scale.secondary, TextAlign::Center);

    for widget in view.layout.widget_rects() {
        let r = widget.rect;
        let cell = map(r.x, r.y, r.width, r.height);
        // A one pixel seam separates the cards.
        let card = DirtyRect { x: cell.x + 1, y: cell.y + 1, w: cell.w.saturating_sub(2), h: cell.h.saturating_sub(2) };
        ops.push(RenderOp::FillRect { rect: card, rgba: 0x2A3236FF });
        let content = DirtyRect { x: card.x + 2, w: card.w.saturating_sub(4), ..card };
        push_text(ops, widget_label(widget.id), content, dpi, 0xE0E7EFFF, type_scale.caption, TextAlign::Center);
    }
}

fn widget_label(id: catplay_fb::split_screen::WidgetId) -> &'static str {
    use catplay_fb::split_screen::WidgetId;
    match id {
        WidgetId::Clock => "Clock",
        WidgetId::Connection => "Link",
        WidgetId::Audio => "Audio",
        WidgetId::Media => "Media",
        WidgetId::Network => "Network",
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    ops: &mut Vec<RenderOp>,
    geometry: &super::native_dashboard::layout::Geometry,
    bounds: super::native_dashboard::layout::Rect,
    label: &str,
    value: &str,
    tone: Tone,
    dpi: f32,
    type_scale: &TypeScale,
) {
    let Some((x, y, w, h)) = geometry.pixels(bounds) else {
        return;
    };
    let rect = DirtyRect { x, y, w, h };
    let pad = (w / 25).max(1);
    let focused = tone == Tone::Focus;
    let card = matches!(tone, Tone::Normal | Tone::Focus);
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
    let color = match tone {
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
    if tone == Tone::Title {
        // Compact logo badge at the right end of the header; the title keeps the rest.
        let side = h.min(w / 4);
        ops.push(logo_op(DirtyRect {
            x: x + w - side,
            y: y + (h - side) / 2,
            w: side,
            h: side,
        }));
        push_text(
            ops,
            label,
            DirtyRect {
                w: content.w.saturating_sub(side),
                ..content
            },
            dpi,
            color,
            type_scale.title,
            TextAlign::Left,
        );
    } else if value.is_empty() {
        push_text(
            ops,
            label,
            content,
            dpi,
            color,
            if tone == Tone::Muted {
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
            ops,
            label,
            DirtyRect { w: label_w, ..content },
            dpi,
            color,
            type_scale.label,
            TextAlign::Left,
        );
        push_text(
            ops,
            value,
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

/// Font sizes in pixels, shared by the dashboard and pairing screens. They follow
/// the screen height (limited by width on narrow screens), never the text length.
struct TypeScale {
    /// The six-digit pairing code on the native confirmation screen.
    code: f32,
    title: f32,
    label: f32,
    secondary: f32,
    caption: f32,
}

impl TypeScale {
    fn new(width: i32, height: i32) -> Self {
        let base = (height as f32).min(width as f32 * 0.75);
        Self {
            code: base * 0.2,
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

/// Printable phone name capped at 32 characters. Control and bidi characters are
/// dropped and a cut name ends in "...", so no name can alter the layout.
fn bounded_name(device: &str) -> String {
    const MAX: usize = 32;
    let clean: String = device
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect();
    let clean = clean.trim();
    if clean.chars().count() > MAX {
        let cut: String = clean.chars().take(MAX - 3).collect();
        format!("{}...", cut.trim_end())
    } else {
        clean.to_owned()
    }
}

fn pairing_ops(device: &str, pin: &str, car_confirms: bool, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    let mut ops = ASSET_OPS.to_vec();
    ops.push(RenderOp::SetBackground { rgba: THEME_BG });
    if !dpi.is_finite() || dpi <= 0.0 || width <= 0 || height <= 0 {
        return ops;
    }
    let (w, h) = (width as u32, height as u32);
    let at = |permille: u32| h * permille / 1000;
    let logo = at(300).min(w * 2 / 5);
    ops.push(logo_op(DirtyRect {
        x: (w - logo) / 2,
        y: at(40),
        w: logo,
        h: logo,
    }));

    // A digits-only value longer than six characters is invalid, not "no code".
    if pin.len() > 6 && pin.chars().all(|c| c.is_ascii_digit()) {
        return ops;
    }
    let has_code = !pin.is_empty() && pin.chars().all(|c| c.is_ascii_digit());
    let code_line = if has_code {
        format!("{pin:0>6}")
    } else {
        "No code to compare".to_owned()
    };
    let instruction = match (car_confirms, has_code) {
        (true, true) => "Check the code on your phone, then press any key",
        (true, false) => "Unverified pairing: press any key only if you started it",
        (false, true) => "Check the code on your phone. Accept only there",
        (false, false) => "Unverified pairing: accept only on your phone",
    };
    // This screen has no buttons: declining happens on the phone.
    let decline = "To decline, tap Cancel or Don't Pair on your phone";
    let name = bounded_name(device);
    let type_scale = TypeScale::new(width, height);
    let lines = [
        (instruction, at(400), at(90), type_scale.secondary, 0xA6B3C2FF),
        (name.as_str(), at(500), at(100), type_scale.label, 0xF5F8FCFF),
        (
            code_line.as_str(),
            at(620),
            at(230),
            if has_code { type_scale.code } else { type_scale.label },
            0xFFFFFFFF,
        ),
        (decline, at(870), at(90), type_scale.secondary, 0xA6B3C2FF),
    ];
    for (text, y, line_h, size_px, color) in lines {
        if text.is_empty() {
            continue;
        }
        let rect = DirtyRect {
            x: w / 20,
            y,
            w: w - 2 * (w / 20),
            h: line_h,
        };
        push_text(&mut ops, text, rect, dpi, color, size_px, TextAlign::Center);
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
    // Header and page rows come from the dashboard Home, so labels and values match.
    let status = Status {
        phone: view.phone,
        ..Status::default()
    };
    let home = View::new(Page::Home, view.focus.index(), status);
    if let Some(title) = home.lines[0] {
        let bounds = super::native_dashboard::layout::Rect { y: 30, ..title.bounds };
        draw_line(&mut ops, &geometry, bounds, title.label, title.value, title.tone, dpi, &type_scale);
    }
    for button in SessionButton::ALL {
        let label = match button {
            SessionButton::Resume => "Resume CarPlay",
            SessionButton::BackToCar => "Back to car",
            page => {
                if let Some(row) = home.lines[page.index() + 1] {
                    draw_line(&mut ops, &geometry, page.bounds(), row.label, row.value, row.tone, dpi, &type_scale);
                }
                continue;
            }
        };
        push_button(&mut ops, &geometry, button.bounds(), label, view.focus == button, dpi, type_scale.label);
    }
    // The logo stays cached, as on the dashboard pages.
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops
}

/// Fills one touch target and centers its label. `accent` marks the primary action.
fn push_pair_button(
    ops: &mut Vec<RenderOp>,
    geometry: &super::native_dashboard::layout::Geometry,
    bounds: super::native_dashboard::layout::Rect,
    text: &str,
    accent: bool,
    dpi: f32,
    size_px: f32,
) {
    let Some((x, y, w, h)) = geometry.pixels(bounds) else {
        return;
    };
    let rect = DirtyRect { x, y, w, h };
    ops.push(RenderOp::FillRect {
        rect,
        rgba: if accent { 0x214B4BFF } else { CARD_COLOR },
    });
    // Accent stripe on the left edge of Pair, neutral grey on Cancel.
    ops.push(RenderOp::FillRect {
        rect: DirtyRect { w: (w / 60).max(2), ..rect },
        rgba: if accent { 0x80E3D5FF } else { 0x5A6670FF },
    });
    push_text(
        ops,
        text,
        DirtyRect { x: x + 4, w: w.saturating_sub(8), ..rect },
        dpi,
        0xF5F8FCFF,
        size_px,
        TextAlign::Center,
    );
}

/// One centered full-width line inside a 1000x1000 normalized row.
fn push_pair_line(
    ops: &mut Vec<RenderOp>,
    geometry: &super::native_dashboard::layout::Geometry,
    y: u16,
    h: u16,
    text: &str,
    color: u32,
    size_px: f32,
    dpi: f32,
) {
    use super::native_dashboard::layout::Rect;
    if let Some((x, y, w, h)) = geometry.pixels(Rect { x: 60, y, w: 880, h }) {
        push_text(ops, text, DirtyRect { x, y, w, h }, dpi, color, size_px, TextAlign::Center);
    }
}

fn native_pairing_ops(device: &str, pin: Option<u32>, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
    use super::native_dashboard::{
        controller::{PAIR_CANCEL, PAIR_CONFIRM},
        layout::Geometry,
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
    // An out-of-range code is never shown as a different number: draw nothing actionable.
    if pin.is_some_and(|pin| pin > 999_999) {
        return ops;
    }
    let name = bounded_name(device);
    let name = if name.is_empty() { "Unknown phone".to_owned() } else { name };
    let type_scale = TypeScale::new(width, height);
    ops.extend_from_slice(&ASSET_OPS);
    push_pair_line(&mut ops, &geometry, 30, 110, "Pair with this phone?", 0xA6B3C2FF, type_scale.secondary, dpi);
    push_pair_line(&mut ops, &geometry, 140, 110, &name, 0xF5F8FCFF, type_scale.title, dpi);
    if let Some(pin) = pin {
        // Always six digits: a code such as 004271 must keep its leading zeros.
        push_pair_line(&mut ops, &geometry, 260, 250, &format!("{:06}", pin), 0xFFFFFFFF, type_scale.code, dpi);
        push_pair_line(&mut ops, &geometry, 520, 100, "Pair only if this code matches your phone", 0xA6B3C2FF, type_scale.secondary, dpi);
    } else {
        push_pair_line(&mut ops, &geometry, 290, 150, "No code to compare", 0xFFFFFFFF, type_scale.title, dpi);
        push_pair_line(&mut ops, &geometry, 460, 160, "Unverified pairing. Pair only if you started it on this phone", 0xA6B3C2FF, type_scale.secondary, dpi);
    }
    push_pair_button(&mut ops, &geometry, PAIR_CANCEL, "Cancel", false, dpi, type_scale.title);
    push_pair_button(&mut ops, &geometry, PAIR_CONFIRM, "Pair", true, dpi, type_scale.title);
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops.push(RenderOp::ReleaseAsset { id: "logo".into() });
    ops
}

/// After the car confirmed: the pairing is not complete until the phone finishes.
fn native_pairing_setup_ops(device: &str, width: i32, height: i32, dpi: f32) -> Vec<RenderOp> {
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
    let name = bounded_name(device);
    let name = if name.is_empty() { "your phone".to_owned() } else { name };
    let type_scale = TypeScale::new(width, height);
    ops.extend_from_slice(&ASSET_OPS);
    push_pair_line(&mut ops, &geometry, 80, 140, "Confirmed on the car", 0xF5F8FCFF, type_scale.title, dpi);
    push_pair_line(&mut ops, &geometry, 240, 120, &name, 0x80E3D5FF, type_scale.title, dpi);
    push_pair_line(&mut ops, &geometry, 400, 120, "Continue setup on your phone", 0xF5F8FCFF, type_scale.label, dpi);
    push_pair_line(&mut ops, &geometry, 540, 110, "Accept any prompt there and connect CarPlay", 0xA6B3C2FF, type_scale.secondary, dpi);
    push_pair_line(&mut ops, &geometry, 690, 100, "Waiting for the phone...", 0xA6B3C2FF, type_scale.secondary, dpi);
    push_button(&mut ops, &geometry, SETUP_BACK, "Back to CatPlay", true, dpi, type_scale.label);
    ops.push(RenderOp::ReleaseFont { id: "font".into() });
    ops.push(RenderOp::ReleaseAsset { id: "logo".into() });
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
            car_confirms: true,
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
                [
                    "Check the code on your phone, then press any key",
                    "iPhone van Bas with a long de...",
                    "459608",
                    "To decline, tap Cancel or Don't Pair on your phone"
                ]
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
    fn native_pairing_layouts_stay_within_bounds_without_overlap() {
        for (w, h) in SIZES {
            for pin in [Some(123456), Some(4271), Some(0), None] {
                for device in ["Demo phone", &"W".repeat(64), "", "Bas\u{202e}\n\u{0}phone"] {
                    let state = UiState::NativePairing {
                        token: 1,
                        device: device.into(),
                        pin,
                    };
                    assert_layout(&state, w, h);
                }
            }
            let setup = UiState::NativePairingSetup { device: "W".repeat(64) };
            assert_layout(&setup, w, h);
            assert_layout(&UiState::Pairing { device: "W".repeat(64), pin: "004271".into(), car_confirms: true }, w, h);
        }
    }

    fn draw_texts(state: &UiState) -> Vec<String> {
        state
            .as_ops(800, 480, 160.0)
            .into_iter()
            .filter_map(|op| match op {
                RenderOp::DrawText { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn native_pairing_shows_name_zero_padded_code_and_both_targets() {
        let state = UiState::NativePairing { token: 7, device: "Bas iPhone".into(), pin: Some(4271) };
        let texts = draw_texts(&state);
        assert!(texts.contains(&"Bas iPhone".to_owned()), "{texts:?}");
        assert!(texts.contains(&"004271".to_owned()), "{texts:?}");
        assert!(texts.contains(&"Pair".to_owned()) && texts.contains(&"Cancel".to_owned()), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("Confirmed") || t.contains("paired")), "{texts:?}");
        // Both touch targets are drawn at full size and do not overlap.
        let buttons: Vec<_> = state
            .as_ops(800, 480, 160.0)
            .into_iter()
            .filter_map(|op| match op {
                RenderOp::FillRect { rect, rgba } if rect.w > 100 => Some((rect, rgba)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons.len(), 2);
        assert!(buttons.iter().all(|(r, _)| r.w >= 300 && r.h >= 100), "{:?}", buttons.iter().map(|b| (b.0.w, b.0.h)).collect::<Vec<_>>());
        assert!(buttons[0].0.x + buttons[0].0.w <= buttons[1].0.x);
    }

    #[test]
    fn native_pairing_without_code_is_honest() {
        let state = UiState::NativePairing { token: 7, device: "Lab".into(), pin: None };
        let texts = draw_texts(&state);
        assert!(texts.iter().any(|t| t == "No code to compare"), "{texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("Unverified pairing")), "{texts:?}");
        assert!(!texts.iter().any(|t| t.chars().filter(char::is_ascii_digit).count() >= 6), "{texts:?}");
    }

    #[test]
    fn out_of_range_codes_are_rejected_not_wrapped() {
        let native = UiState::NativePairing { token: 7, device: "Lab".into(), pin: Some(1_234_567) };
        assert!(draw_texts(&native).is_empty(), "{:?}", draw_texts(&native));
        let wrapped = UiState::NativePairing { token: 7, device: "Lab".into(), pin: Some(1_000_001) };
        assert!(draw_texts(&wrapped).is_empty());
        let fallback = UiState::Pairing { device: "Lab".into(), pin: "1234567".into(), car_confirms: true };
        assert!(draw_texts(&fallback).is_empty(), "{:?}", draw_texts(&fallback));
        let max = UiState::NativePairing { token: 7, device: "Lab".into(), pin: Some(999_999) };
        assert!(draw_texts(&max).iter().any(|t| t == "999999"));
    }

    #[test]
    fn native_pairing_name_is_bounded_and_printable() {
        let state = UiState::NativePairing { token: 7, device: format!("{}\u{202e}\n", "W".repeat(80)), pin: Some(1) };
        let texts = draw_texts(&state);
        let name = texts.iter().find(|t| t.starts_with('W')).expect("name drawn");
        assert_eq!(name.chars().count(), 32);
        assert!(name.ends_with("..."));
        assert_eq!(bounded_name("\u{202e}\u{0}"), "");
    }

    #[test]
    fn setup_screen_does_not_claim_pairing_is_complete() {
        let texts = draw_texts(&UiState::NativePairingSetup { device: "Bas iPhone".into() });
        assert!(texts.iter().any(|t| t == "Confirmed on the car"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Continue setup on your phone"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.to_lowercase().contains("paired") || t.contains("Connected")), "{texts:?}");
    }

    #[test]
    fn setup_screen_offers_one_full_size_back_button_and_no_pairing_actions() {
        let state = UiState::NativePairingSetup { device: "Bas iPhone".into() };
        let texts = draw_texts(&state);
        assert!(texts.iter().any(|t| t == "Back to CatPlay"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Pair" || t == "Cancel"), "{texts:?}");
        let buttons: Vec<_> = state
            .as_ops(800, 480, 160.0)
            .into_iter()
            .filter_map(|op| match op {
                RenderOp::FillRect { rect, .. } if rect.w > 100 => Some(rect),
                _ => None,
            })
            .collect();
        assert_eq!(buttons.len(), 1);
        assert!(buttons[0].w >= 600 && buttons[0].h >= 60, "{:?}", (buttons[0].w, buttons[0].h));
    }

    #[test]
    fn fallback_explains_declining_on_the_phone_without_fake_buttons() {
        for car_confirms in [false, true] {
            for pin in ["004271", "JUST WORKS (no MITM)"] {
                let state = UiState::Pairing { device: "Lab".into(), pin: pin.into(), car_confirms };
                let texts = draw_texts(&state);
                assert!(texts.iter().any(|t| t.starts_with("To decline") && t.contains("on your phone")), "{texts:?}");
                assert!(!texts.iter().any(|t| t == "Cancel" || t == "Pair" || t == "Back to CatPlay"), "{texts:?}");
                let fills = state.as_ops(800, 480, 160.0).into_iter().filter(|op| matches!(op, RenderOp::FillRect { .. })).count();
                assert_eq!(fills, 0);
            }
        }
    }

    #[test]
    fn fallback_without_code_or_car_confirmation_is_honest() {
        let state = UiState::Pairing { device: "Lab".into(), pin: "JUST WORKS (no MITM)".into(), car_confirms: false };
        let texts = draw_texts(&state);
        assert!(texts.iter().any(|t| t == "No code to compare"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("press any key")), "{texts:?}");
        let state = UiState::Pairing { device: "Lab".into(), pin: "42".into(), car_confirms: true };
        assert!(draw_texts(&state).contains(&"000042".to_owned()));
    }

    #[test]
    fn layout_designer_screens_stay_within_bounds_without_overlap() {
        use super::super::native_dashboard::designer::Designer;
        use catplay_fb::layout_designer::Preset;
        use catplay_fb::split_screen::SplitConfig;
        let saved = [
            ("off", ""),
            ("side", "clock,connection,audio,media,network"),
            ("left", "clock,connection,audio,media,network"),
            ("bottom", "clock,connection,audio,media,network"),
        ];
        for (w, h) in SIZES.into_iter().chain([(2560, 1600)]) {
            for (mode, widgets) in saved {
                let view = Designer::new(SplitConfig::parse(mode, widgets), w as u32, h as u32).view();
                if w >= 800 {
                    assert_eq!(view.preset, Preset::of(SplitConfig::parse(mode, widgets).mode), "{w}x{h}");
                }
                let state = UiState::NativeLayoutDesigner(view);
                assert_layout(&state, w, h);
                assert!(draw_texts(&state).iter().any(|t| t == "Preview only - video unchanged"));
            }
        }
    }

    #[test]
    fn dashboard_and_pairing_layouts_stay_within_bounds() {
        use super::super::native_dashboard::presentation::{Availability, PhoneState};
        let status = Status {
            preview_available: false,
            phone: PhoneState::Disconnected,
            bluetooth: Availability::Unavailable,
            wifi: Availability::Unavailable,
            projection: Availability::Unavailable,
            vehicle_data: Availability::Unavailable,
            kernel_pairing_window: Some(true),
            phones_available: false,
            layout_designer: None,
        };
        for (w, h) in SIZES {
            for page in [Page::Home, Page::Connections, Page::Diagnostics, Page::About] {
                let state = UiState::NativeDashboard(View::new(page, 1, status));
                assert_eq!(logo_count(&state.as_ops(w, h, 160.0)), 1);
                assert_layout(&state, w, h);
            }
            for car_confirms in [true, false] {
                let state = UiState::Pairing {
                    device: "iPhone van Bas with a long device name".into(),
                    pin: "459608".into(),
                    car_confirms,
                };
                assert_layout(&state, w, h);
            }
        }
    }

    #[test]
    fn theme_is_dark_charcoal() {
        assert_eq!(THEME_BG.to_be_bytes(), [0x0E, 0x11, 0x12, 0xFF]);
        // Debug builds keep their red marker on non-pairing screens; release builds use the theme.
        #[cfg(not(debug_assertions))]
        assert_eq!(BG_COLOR, THEME_BG);
    }

    /// Fallback pairing screens paint the charcoal theme in debug and release
    /// builds alike, with no visible logo box.
    #[test]
    fn fallback_pairing_screens_render_charcoal_background() {
        let states = [
            UiState::Pairing { device: "Demo".into(), pin: "004271".into(), car_confirms: true },
            UiState::Pairing { device: "Demo".into(), pin: "004271".into(), car_confirms: false },
            UiState::Pairing { device: "Demo".into(), pin: "JUST WORKS (no MITM)".into(), car_confirms: true },
            UiState::Pairing { device: "Demo".into(), pin: "JUST WORKS (no MITM)".into(), car_confirms: false },
        ];
        for state in states {
            let ops = state.as_ops(800, 480, 160.0);
            let set: Vec<u32> = ops
                .iter()
                .filter_map(|op| match op {
                    RenderOp::SetBackground { rgba } => Some(*rgba),
                    _ => None,
                })
                .collect();
            assert_eq!(set, [THEME_BG], "{:?}", draw_texts(&state));
            let mut r = Renderer::new(800, 480, 160.0);
            r.execute(&ops).unwrap();
            let px = r.framebuffer().rgba();
            for (x, y) in [(0usize, 0usize), (799, 0), (0, 479), (799, 479), (330, 20), (470, 20), (400, 470)] {
                let i = (y * 800 + x) * 4;
                assert_eq!(px[i..i + 4], THEME_BG.to_be_bytes(), "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn logo_border_matches_theme_background() {
        use super::super::native_dashboard::theme::{DAY_BACKGROUND, Theme};

        for (theme, background) in [(Theme::Night, THEME_BG), (Theme::Day, DAY_BACKGROUND)] {
            let mut ops = ASSET_OPS.to_vec();
            ops.push(RenderOp::SetBackground { rgba: THEME_BG });
            ops.push(logo_op(DirtyRect {
                x: 0,
                y: 0,
                w: 512,
                h: 512,
            }));
            theme.apply(&mut ops);
            let mut r = Renderer::new(512, 512, 160.0);
            r.execute(&ops).unwrap();
            let pixels = r.framebuffer().rgba();
            for y in 0..512 {
                for x in 0..512 {
                    if x < 16 || y < 16 || x >= 496 || y >= 496 {
                        let i = (y * 512 + x) * 4;
                        assert_eq!(
                            pixels[i..i + 4],
                            background.to_be_bytes(),
                            "{theme:?} logo box visible at {x},{y}"
                        );
                    }
                }
            }
            // The logo itself is still drawn over the clear background.
            let center = (256 * 512 + 256) * 4;
            assert_ne!(pixels[center..center + 4], background.to_be_bytes(), "{theme:?}");
        }
    }

    #[test]
    fn day_logo_wordmark_is_dark_ink() {
        use super::super::native_dashboard::theme::Theme;

        let pixel = |theme: Theme| {
            let mut ops = ASSET_OPS.to_vec();
            ops.push(RenderOp::SetBackground { rgba: THEME_BG });
            ops.push(logo_op(DirtyRect {
                x: 0,
                y: 0,
                w: 512,
                h: 512,
            }));
            theme.apply(&mut ops);
            let mut r = Renderer::new(512, 512, 160.0);
            r.execute(&ops).unwrap();
            let i = (349 * 512 + 141) * 4;
            r.framebuffer().rgba()[i..i + 4].to_vec()
        };
        // Day wordmark ink is #1A1E21; Night keeps the original light wordmark.
        let day_ink = pixel(Theme::Day);
        assert_eq!(day_ink, [26, 30, 33, 255]);
        let night = pixel(Theme::Night);
        assert!(night[0] > 180 && night[1] > 180 && night[2] > 180, "{night:?}");
        // Dark ink on the Day panel clears 4.5:1 contrast.
        let luminance = |rgb: [u8; 3]| {
            let channel = |c: u8| {
                let c = f64::from(c) / 255.0;
                if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * channel(rgb[0]) + 0.7152 * channel(rgb[1]) + 0.0722 * channel(rgb[2])
        };
        let contrast = (luminance([221, 226, 229]) + 0.05) / (luminance([26, 30, 33]) + 0.05);
        assert!(contrast >= 4.5, "wordmark contrast {contrast:.2}");

        // Interior cat line art (nose/eyes/whiskers/mouth/chin arc) stays dark, not keyed to Day bg.
        let mut ops = ASSET_OPS.to_vec();
        ops.push(RenderOp::SetBackground { rgba: THEME_BG });
        ops.push(logo_op(DirtyRect {
            x: 0,
            y: 0,
            w: 512,
            h: 512,
        }));
        Theme::Day.apply(&mut ops);
        let mut r = Renderer::new(512, 512, 160.0);
        r.execute(&ops).unwrap();
        let pixels = r.framebuffer().rgba();
        let mut dark_line_art = 0;
        for y in 120..330 {
            for x in 240..420 {
                let i = (y * 512 + x) * 4;
                if pixels[i..i + 3].iter().all(|&c| c < 80) {
                    dark_line_art += 1;
                }
            }
        }
        assert!(dark_line_art >= 2800, "cat dark line art eroded: {dark_line_art}");
        for (x, y) in [(305usize, 215usize), (357, 181), (328, 243)] {
            let i = (y * 512 + x) * 4;
            assert!(pixels[i..i + 3].iter().all(|&c| c < 80), "dark line art at {x},{y}: {:?}", &pixels[i..i + 4]);
            assert_ne!(pixels[i..i + 4], [221, 226, 229, 255], "keyed to Day bg at {x},{y}");
        }
        // Open space beside the cat blends into the Day background (not dark matte).
        let i = (180 * 512 + 445) * 4;
        assert_eq!(pixels[i..i + 4], [221, 226, 229, 255]);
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
