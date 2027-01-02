//! Native renderer for paged split-screen widget cards.
//!
//! [`widget_cards::format_pager_page`](crate::widget_cards::format_pager_page)
//! turns a [`WidgetStripPager`](catplay_raster::widget_strip::WidgetStripPager)
//! into one bounded [`WidgetCardPage`]. This module draws that page onto a
//! `catplay_fb` framebuffer with the shared native [`Theme`]: Night uses the
//! charcoal palette and Day uses the light slate palette from PR #1009/#1026.
//!
//! Rendering is pure with respect to clocks, threads and I/O: [`widget_strip_ops`]
//! returns bounded [`RenderOp`]s and [`render_widget_strip`] executes them into a
//! [`Renderer`]. All geometry uses saturating arithmetic and every drawing step
//! tolerates zero or tiny rectangles, so malformed or undersized strips simply
//! draw less instead of panicking.

use std::cell::RefCell;

use catplay_fb::split_screen::{SplitMode, SplitRect};
use catplay_fb::{Anchor, AssetCache, AssetType, DirtyRect, RenderError, RenderOp, Renderer, TextAlign, UiRect, Unit};
use catplay_raster::widget_strip::{MAX_CARDS_PER_PAGE, PAGE_CONTROL_EXTENT};

pub use crate::ui::native_dashboard::theme::Theme;
use crate::widget_album_art::{ALBUM_ART_THUMBNAIL_EDGE, AlbumArtThumbnail, WidgetAlbumArtCache, with_global_album_art_cache};
use crate::widget_cards::{WidgetCard, WidgetCardContent, WidgetCardPage, supports_album_art};

const ASSET_FONT: &[u8] = include_bytes!("../assets/Exo2-Light.otf");
const FONT_ID: &str = "widget-strip-font";

// Night-centric palette. `Theme::apply` recolours these exact values for Day.
const STRIP_BACKGROUND: u32 = 0x0E1112FF; // Day: #DDE2E5
const CARD_COLOR: u32 = 0x1A1F21FF; // Day: #F6F8F9
const CARD_FOCUS_COLOR: u32 = 0x214B4BFF; // Day: #9FDDD2
const ACCENT_COLOR: u32 = 0x80E3D5FF; // Day: #00594E
const FRAME_COLOR: u32 = 0x2A3236FF; // Day: #C2CBD0
const TEXT_BRIGHT: u32 = 0xF5F8FCFF; // Day: #080C0F
const TEXT_BODY: u32 = 0xE0E7EFFF; // Day: #141B20
const TEXT_MUTED: u32 = 0xA6B3C2FF; // Day: #33404A
const TEXT_ON_CARD_FOCUS: u32 = 0xB5F5ECFF; // Day: #003B34

/// Smallest font size we will ever draw text at. Shrinking below this makes
/// glyphs unreadable on the `800x480` face, so lines that still do not fit
/// are wrapped or truncated instead.
const MIN_FONT_PX: f32 = 10.0;
/// Secondary copy gets a slightly larger floor so wrapped lines stay legible.
const MIN_SECONDARY_FONT_PX: f32 = 11.0;
/// Secondary copy may use up to two lines when the card has the height.
const MAX_SECONDARY_LINES: usize = 2;

/// Draw one widget card page into a display strip.
///
/// `strip` is the display-space strip rectangle (for example `200x480` at
/// `x=600` on an `800x480` display, or `800x120` at `y=360` on an `800x480`
/// display). `mode` selects the pagination axis and `theme` applies the Night
/// or Day palette. The returned ops draw only inside `strip`; they never clear
/// the rest of the framebuffer, so the caller can composite a CarPlay viewport
/// behind the strip.
pub fn widget_strip_ops(page: &WidgetCardPage, strip: SplitRect, mode: SplitMode, dpi: f32, theme: Theme) -> Vec<RenderOp> {
    with_global_album_art_cache(|cache| widget_strip_ops_with_cache(page, strip, mode, dpi, theme, cache))
}

/// Build render ops with a caller-owned persistent [`WidgetAlbumArtCache`].
/// Production renderers keep one cache in the session so unchanged art is
/// decoded once across frames.
pub fn widget_strip_ops_with_cache(
    page: &WidgetCardPage,
    strip: SplitRect,
    mode: SplitMode,
    dpi: f32,
    theme: Theme,
    cache: &mut WidgetAlbumArtCache,
) -> Vec<RenderOp> {
    if strip.width == 0 || strip.height == 0 {
        return Vec::new();
    }
    let dpi = if dpi.is_finite() && dpi > 0.0 { dpi } else { 160.0 };
    let mut ops = Vec::new();
    ops.push(RenderOp::LoadAssetConst {
        id: FONT_ID,
        buf: ASSET_FONT,
        asset_type: AssetType::Font,
    });
    ops.push(RenderOp::FillRect {
        rect: DirtyRect {
            x: strip.x,
            y: strip.y,
            w: strip.width,
            h: strip.height,
        },
        rgba: STRIP_BACKGROUND,
    });
    for card in page.cards.iter().take(MAX_CARDS_PER_PAGE) {
        draw_card(&mut ops, card, strip, dpi, cache);
    }
    if page.page_count > 1 {
        let vertical = match mode {
            SplitMode::Side | SplitMode::Left => true,
            SplitMode::Bottom => false,
            SplitMode::Off => strip.height > strip.width,
        };
        draw_controls(&mut ops, page, strip, vertical, dpi);
    }
    ops.push(RenderOp::ReleaseFont { id: FONT_ID.into() });
    theme.apply(&mut ops);
    ops
}

/// Render one widget card page into `renderer`'s framebuffer.
pub fn render_widget_strip(
    renderer: &mut Renderer,
    page: &WidgetCardPage,
    strip: SplitRect,
    mode: SplitMode,
    dpi: f32,
    theme: Theme,
) -> Result<(), RenderError> {
    with_global_album_art_cache(|cache| render_widget_strip_with_cache(renderer, page, strip, mode, dpi, theme, cache))
}

/// Render one widget card page using a caller-owned persistent
/// [`WidgetAlbumArtCache`].
pub fn render_widget_strip_with_cache(
    renderer: &mut Renderer,
    page: &WidgetCardPage,
    strip: SplitRect,
    mode: SplitMode,
    dpi: f32,
    theme: Theme,
    cache: &mut WidgetAlbumArtCache,
) -> Result<(), RenderError> {
    let ops = widget_strip_ops_with_cache(page, strip, mode, dpi, theme, cache);
    renderer.execute(&ops)
}

fn draw_card(ops: &mut Vec<RenderOp>, card: &WidgetCard, strip: SplitRect, dpi: f32, cache: &mut WidgetAlbumArtCache) {
    let Some(clipped) = clip_to_strip(card.rect, strip) else {
        return;
    };
    let Some(inner) = push_panel(ops, clipped, CARD_COLOR) else {
        return;
    };
    let pad = (inner.w.min(inner.h) / 16).clamp(3, 12);
    let content = inset_rect(inner, pad);
    if content.w == 0 || content.h == 0 {
        return;
    }
    draw_card_content(ops, card, content, dpi, cache);
}

fn draw_card_content(ops: &mut Vec<RenderOp>, card: &WidgetCard, rect: DirtyRect, dpi: f32, cache: &mut WidgetAlbumArtCache) {
    let content = &card.content;
    let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);
    if w < 4 || h < 4 {
        return;
    }
    let progress = content
        .progress
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0));
    let show_progress = progress.is_some() && h >= 28 && w >= 16;
    let (bar_h, bar_gap) = if show_progress {
        ((h / 14).clamp(3, 10), (h / 24).clamp(1, 5))
    } else {
        (0, 0)
    };
    let text_h = h.saturating_sub(bar_h.saturating_add(bar_gap));
    if text_h >= 4 {
        let gap = (text_h / 28).clamp(1, 5);
        let end_y = y.saturating_add(text_h);
        let header_h = (text_h.saturating_mul(18) / 100).max(1);
        let header_y = y;

        draw_card_header(ops, content, x, header_y, w, header_h, gap, dpi);

        let thumbnail = if supports_album_art(card.kind) {
            card.album_art
                .as_ref()
                .and_then(|snapshot| cache.thumbnail(snapshot))
        } else {
            None
        };
        let body_y = header_y.saturating_add(header_h).saturating_add(gap);
        let body_h = end_y.saturating_sub(body_y);
        let art_edge = body_h
            .min(w.saturating_mul(45) / 100)
            .min(ALBUM_ART_THUMBNAIL_EDGE);
        let mut drew_art = false;
        if let Some(thumbnail) = thumbnail.as_ref()
            && art_edge >= 32
            && body_h >= 32
            && w >= 64
        {
            draw_album_art_thumbnail(
                ops,
                thumbnail,
                DirtyRect {
                    x,
                    y: body_y,
                    w: art_edge,
                    h: art_edge,
                },
            );
            let gap_x = gap.max(4);
            let text_x = x.saturating_add(art_edge).saturating_add(gap_x);
            let text_w = x.saturating_add(w).saturating_sub(text_x);
            if text_w >= 8 {
                let primary_h = (art_edge.saturating_mul(42) / 100).max(1);
                let primary_y = body_y;
                let secondary_y = primary_y.saturating_add(primary_h).saturating_add(gap);
                let secondary_h = body_y.saturating_add(art_edge).saturating_sub(secondary_y);
                push_primary_text(ops, content, text_x, primary_y, text_w, primary_h, dpi);
                push_secondary_text(ops, content, text_x, secondary_y, text_w, secondary_h, dpi);
            }
            drew_art = true;
        }

        if !drew_art {
            let primary_h = (text_h.saturating_mul(34) / 100).max(1);
            let primary_y = body_y;
            let primary_h = primary_h.min(end_y.saturating_sub(primary_y));
            let secondary_h = (text_h.saturating_mul(24) / 100).max(1);
            let secondary_y = primary_y.saturating_add(primary_h).saturating_add(gap);
            let secondary_h = secondary_h.min(end_y.saturating_sub(secondary_y));
            push_primary_text(ops, content, x, primary_y, w, primary_h, dpi);
            push_secondary_text(ops, content, x, secondary_y, w, secondary_h, dpi);
        }
    }

    if show_progress && let Some(progress) = progress {
        let bar_y = y.saturating_add(h).saturating_sub(bar_h);
        let bar = DirtyRect { x, y: bar_y, w, h: bar_h };
        ops.push(RenderOp::FillRect {
            rect: bar,
            rgba: FRAME_COLOR,
        });
        let fill_w = progress_fill_width(w, progress);
        if fill_w > 0 {
            ops.push(RenderOp::FillRect {
                rect: DirtyRect { w: fill_w, ..bar },
                rgba: ACCENT_COLOR,
            });
        }
    }
}

fn push_primary_text(ops: &mut Vec<RenderOp>, content: &WidgetCardContent, x: u32, y: u32, w: u32, h: u32, dpi: f32) {
    if h < 3 || content.primary.is_empty() {
        return;
    }
    let primary_px = ((w as f32 * 0.16).min(h as f32 * 0.82)).clamp(MIN_FONT_PX, 30.0);
    push_text(
        ops,
        &content.primary,
        DirtyRect { x, y, w, h },
        dpi,
        TEXT_BRIGHT,
        primary_px,
        TextAlign::Left,
    );
}

fn push_secondary_text(ops: &mut Vec<RenderOp>, content: &WidgetCardContent, x: u32, y: u32, w: u32, h: u32, dpi: f32) {
    if h < 3 || content.secondary.is_empty() {
        return;
    }
    let secondary_px = ((w as f32 * 0.12).min(h as f32 * 0.82)).clamp(MIN_SECONDARY_FONT_PX, 18.0);
    push_wrapped_text(
        ops,
        &content.secondary,
        DirtyRect { x, y, w, h },
        dpi,
        TEXT_BODY,
        secondary_px,
        MIN_SECONDARY_FONT_PX,
        MAX_SECONDARY_LINES,
        TextAlign::Left,
    );
}

fn draw_album_art_thumbnail(ops: &mut Vec<RenderOp>, thumbnail: &AlbumArtThumbnail, rect: DirtyRect) {
    if rect.w < 4 || rect.h < 4 || thumbnail.edge() == 0 {
        return;
    }
    // The thumbnail carries its own rounded corner alpha mask. Blit it directly
    // onto the card surface so transparent corners blend into the card colour;
    // a square border/matte behind it would leave a mismatched corner gap.
    ops.push(RenderOp::BlitRgba {
        rect,
        width: thumbnail.edge(),
        height: thumbnail.edge(),
        pixels: thumbnail.pixels_arc(),
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_card_header(ops: &mut Vec<RenderOp>, content: &WidgetCardContent, x: u32, y: u32, w: u32, header_h: u32, gap: u32, dpi: f32) {
    if header_h < 3 || w == 0 {
        return;
    }
    let title_px = (header_h as f32 * 0.72).clamp(MIN_FONT_PX, 18.0);
    let badge_px = (header_h as f32 * 0.60).clamp(MIN_FONT_PX, 14.0);
    let mut title_w = w;
    let badge_text = normalize_glyphs(&content.badge);
    if !badge_text.is_empty() && header_h >= 6 && w >= 24 {
        let measured = measure_text(&badge_text, badge_px);
        let badge_pad = (badge_px * 0.45).round().clamp(2.0, 6.0) as u32;
        let desired = measured.ceil().max(0.0) as u32;
        let desired = desired.saturating_add(badge_pad.saturating_mul(2));
        let max_badge = (w.saturating_mul(3) / 5).max(1);
        let badge_w = desired.min(max_badge).min(w);
        if badge_w >= 8 {
            let badge_x = x.saturating_add(w.saturating_sub(badge_w));
            ops.push(RenderOp::FillRect {
                rect: DirtyRect {
                    x: badge_x,
                    y,
                    w: badge_w,
                    h: header_h,
                },
                rgba: CARD_FOCUS_COLOR,
            });
            let inset = (badge_w / 16).clamp(1, 4).min(badge_w / 2);
            push_text(
                ops,
                &badge_text,
                DirtyRect {
                    x: badge_x.saturating_add(inset),
                    y,
                    w: badge_w.saturating_sub(inset.saturating_mul(2)),
                    h: header_h,
                },
                dpi,
                TEXT_ON_CARD_FOCUS,
                badge_px,
                TextAlign::Center,
            );
            title_w = w.saturating_sub(badge_w.saturating_add(gap));
        }
    }
    if !content.title.is_empty() && title_w >= 4 {
        push_text(
            ops,
            &content.title,
            DirtyRect {
                x,
                y,
                w: title_w,
                h: header_h,
            },
            dpi,
            TEXT_MUTED,
            title_px,
            TextAlign::Left,
        );
    }
}

fn draw_controls(ops: &mut Vec<RenderOp>, page: &WidgetCardPage, strip: SplitRect, vertical: bool, dpi: f32) {
    if strip.width == 0 || strip.height == 0 {
        return;
    }
    let (prev, indicator, next) = if vertical {
        let height = PAGE_CONTROL_EXTENT.min(strip.height);
        let y = strip.y.saturating_add(strip.height.saturating_sub(height));
        let width = strip.width;
        let edge0 = strip.x;
        let edge1 = strip.x.saturating_add(span_offset(width, 1, 3));
        let edge2 = strip.x.saturating_add(span_offset(width, 2, 3));
        let edge3 = strip.x.saturating_add(width);
        (
            DirtyRect {
                x: edge0,
                y,
                w: edge1.saturating_sub(edge0),
                h: height,
            },
            DirtyRect {
                x: edge1,
                y,
                w: edge2.saturating_sub(edge1),
                h: height,
            },
            DirtyRect {
                x: edge2,
                y,
                w: edge3.saturating_sub(edge2),
                h: height,
            },
        )
    } else {
        let width = PAGE_CONTROL_EXTENT.min(strip.width);
        let x = strip.x.saturating_add(strip.width.saturating_sub(width));
        let height = strip.height;
        let edge0 = strip.y;
        let edge1 = strip.y.saturating_add(span_offset(height, 1, 3));
        let edge2 = strip.y.saturating_add(span_offset(height, 2, 3));
        let edge3 = strip.y.saturating_add(height);
        (
            DirtyRect {
                x,
                y: edge0,
                w: width,
                h: edge1.saturating_sub(edge0),
            },
            DirtyRect {
                x,
                y: edge1,
                w: width,
                h: edge2.saturating_sub(edge1),
            },
            DirtyRect {
                x,
                y: edge2,
                w: width,
                h: edge3.saturating_sub(edge2),
            },
        )
    };
    draw_control_button(ops, prev, "Prev", TEXT_BODY, dpi);
    let current = page
        .page
        .min(page.page_count.saturating_sub(1))
        .saturating_add(1);
    let indicator_text = format!("{current}/{}", page.page_count);
    draw_control_button(ops, indicator, &indicator_text, TEXT_ON_CARD_FOCUS, dpi);
    draw_control_button(ops, next, "Next", TEXT_BODY, dpi);
}

fn draw_control_button(ops: &mut Vec<RenderOp>, rect: DirtyRect, label: &str, color: u32, dpi: f32) {
    if rect.w == 0 || rect.h == 0 || label.is_empty() {
        return;
    }
    let Some(inner) = push_panel(ops, rect, CARD_COLOR) else {
        return;
    };
    if inner.w < 6 || inner.h < 4 {
        return;
    }
    let pad_x = (inner.w / 10).clamp(1, 6);
    let pad_y = (inner.h / 10).clamp(1, 4);
    let text_rect = DirtyRect {
        x: inner.x.saturating_add(pad_x),
        y: inner.y.saturating_add(pad_y),
        w: inner.w.saturating_sub(pad_x.saturating_mul(2)),
        h: inner.h.saturating_sub(pad_y.saturating_mul(2)),
    };
    if text_rect.w == 0 || text_rect.h == 0 {
        return;
    }
    // Use most of the button width so Prev/Next/page numbers stay legible on
    // the 48 px-wide controls of an 800x120 bottom strip.
    let size_px = ((text_rect.h as f32 * 0.78).min(text_rect.w as f32 * 0.34)).clamp(MIN_FONT_PX, 18.0);
    push_text(ops, label, text_rect, dpi, color, size_px, TextAlign::Center);
}

fn push_panel(ops: &mut Vec<RenderOp>, rect: DirtyRect, fill: u32) -> Option<DirtyRect> {
    if rect.w == 0 || rect.h == 0 {
        return None;
    }
    let seam = u32::from(rect.w > 4 && rect.h > 4);
    let outer = inset_rect(rect, seam);
    if outer.w == 0 || outer.h == 0 {
        return None;
    }
    ops.push(RenderOp::FillRect {
        rect: outer,
        rgba: FRAME_COLOR,
    });
    let border = u32::from(outer.w >= 4 && outer.h >= 4);
    let inner = inset_rect(outer, border);
    if inner.w == 0 || inner.h == 0 {
        return None;
    }
    ops.push(RenderOp::FillRect { rect: inner, rgba: fill });
    Some(inner)
}

fn progress_fill_width(width: u32, progress: f32) -> u32 {
    if width == 0 || !progress.is_finite() {
        return 0;
    }
    let ratio = progress.clamp(0.0, 1.0);
    ((width as f32 * ratio).round() as u32).min(width)
}

fn inset_rect(rect: DirtyRect, amount: u32) -> DirtyRect {
    DirtyRect {
        x: rect.x.saturating_add(amount),
        y: rect.y.saturating_add(amount),
        w: rect.w.saturating_sub(amount.saturating_mul(2)),
        h: rect.h.saturating_sub(amount.saturating_mul(2)),
    }
}

fn clip_to_strip(rect: SplitRect, strip: SplitRect) -> Option<DirtyRect> {
    if rect.width == 0 || rect.height == 0 || strip.width == 0 || strip.height == 0 {
        return None;
    }
    let left = rect.x.max(strip.x);
    let top = rect.y.max(strip.y);
    let right = rect
        .x
        .saturating_add(rect.width)
        .min(strip.x.saturating_add(strip.width));
    let bottom = rect
        .y
        .saturating_add(rect.height)
        .min(strip.y.saturating_add(strip.height));
    if right <= left || bottom <= top {
        return None;
    }
    Some(DirtyRect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    })
}

fn span_offset(length: u32, index: usize, count: usize) -> u32 {
    if count == 0 {
        return 0;
    }
    ((u64::from(length) * index as u64) / count as u64) as u32
}

fn text_width(text: &str, size_px: u32) -> Option<f32> {
    thread_local! {
        static METRICS: RefCell<AssetCache> = RefCell::new(AssetCache::new());
    }
    METRICS.with_borrow_mut(|cache| {
        cache.load_font(FONT_ID.into(), ASSET_FONT.to_vec()).ok()?;
        let font = cache.load_font_scale(FONT_ID.into(), size_px).ok()?;
        Some(font.measure_text_width(text))
    })
}

fn measure_text(text: &str, size_px: f32) -> f32 {
    let size = size_px.round().clamp(1.0, 512.0);
    text_width(text, size as u32).unwrap_or_else(|| text.chars().count() as f32 * size_px * 0.6)
}

/// Replace decorative Unicode glyphs the embedded Exo 2 subset does not cover
/// with clean ASCII equivalents, and collapse whitespace. Without this the
/// Route badge's `→ Turn right` renders a blank advance gap before `Turn right`.
fn normalize_glyphs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        let replacement = match ch {
            '↑' => Some("^"),
            '↓' => Some("v"),
            '←' => Some("<"),
            '→' => Some(">"),
            '↔' => Some("<>"),
            '↶' => Some("U"),
            '↻' | '↺' => Some(""),
            '↰' => Some("<"),
            '↱' => Some(">"),
            '↖' => Some("<^"),
            '↗' => Some("^>"),
            '↘' => Some("v>"),
            '↙' => Some("<v"),
            '✓' => Some("OK"),
            '■' => Some("#"),
            _ => None,
        };
        if let Some(replacement) = replacement {
            if replacement.is_empty() {
                continue;
            }
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push_str(replacement);
        } else if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

/// Truncate `text` to `max_width`, ending with `...` on a char boundary.
fn truncate_with_ellipsis(text: &str, size_px: u32, max_width: f32) -> String {
    if max_width <= 0.0 {
        return String::new();
    }
    if measure_text(text, size_px as f32) <= max_width {
        return text.to_owned();
    }
    let ellipsis = "...";
    if measure_text(ellipsis, size_px as f32) > max_width {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    for len in (0..chars.len()).rev() {
        let prefix: String = chars[..len].iter().collect();
        let prefix = prefix.trim_end();
        let candidate = format!("{prefix}...");
        if measure_text(&candidate, size_px as f32) <= max_width {
            return candidate;
        }
    }
    ellipsis.to_owned()
}

/// Greedy word-aware wrap into at most `max_lines`; the final line is
/// truncated with `...` when the remaining text still does not fit.
fn wrap_text_lines(text: &str, size_px: u32, max_width: f32, max_lines: usize) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut remaining = text.trim();
    if remaining.is_empty() || max_lines == 0 || max_width <= 0.0 {
        return (lines, !remaining.is_empty());
    }
    for line_index in 0..max_lines {
        if remaining.is_empty() {
            break;
        }
        let fits = measure_text(remaining, size_px as f32) <= max_width;
        if fits {
            lines.push(remaining.to_owned());
            remaining = "";
            break;
        }
        if line_index + 1 == max_lines {
            let truncated = truncate_with_ellipsis(remaining, size_px, max_width);
            if !truncated.is_empty() {
                lines.push(truncated);
            }
            return (lines, true);
        }
        let mut break_at = 0usize;
        for (index, ch) in remaining.char_indices() {
            let end = index + ch.len_utf8();
            if measure_text(&remaining[..end], size_px as f32) <= max_width {
                break_at = end;
            } else {
                break;
            }
        }
        if break_at == 0 {
            break_at = remaining.chars().next().map(char::len_utf8).unwrap_or(0);
        }
        let prefix = &remaining[..break_at];
        let split = prefix
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(index, _)| index)
            .filter(|&index| index > 0)
            .unwrap_or(break_at);
        let line = remaining[..split].trim_end();
        if line.is_empty() {
            let end = remaining.chars().next().map(char::len_utf8).unwrap_or(0);
            lines.push(remaining[..end].to_owned());
            remaining = remaining[end..].trim_start();
            continue;
        }
        lines.push(line.to_owned());
        remaining = remaining[split..].trim_start();
    }
    let truncated = !remaining.is_empty();
    (lines, truncated)
}

fn push_text_line(
    ops: &mut Vec<RenderOp>,
    text: &str,
    rect_x: u32,
    rect_w: u32,
    top_y: f32,
    dpi: f32,
    color: u32,
    size_px: f32,
    align: TextAlign,
) {
    let x = match align {
        TextAlign::Left => rect_x as f32,
        TextAlign::Center => rect_x as f32 + rect_w as f32 / 2.0,
        TextAlign::Right => rect_x.saturating_add(rect_w) as f32,
    };
    ops.push(RenderOp::DrawText {
        text: text.to_owned(),
        rect: UiRect {
            x: Unit::Px(x),
            // FontRenderer adds the ascent to this y coordinate, so half the
            // size above the midpoint centers the glyphs in the row.
            y: Unit::Px(top_y),
            w: Unit::Px(0.0),
            h: Unit::Px(0.0),
            anchor: Anchor::BaselineLeft,
        },
        align,
        font_id: FONT_ID.into(),
        font_size_pt: size_px * 72.0 / dpi,
        // Legacy glyph blender consumes low RGB bytes in framebuffer byte order.
        color: color.swap_bytes() & 0x00FF_FFFF,
    });
}

/// Draw one line vertically centered in `rect`. Shrinks to fit down to
/// [`MIN_FONT_PX`], then truncates with `...`; never shrinks to 1 px.
fn push_text(ops: &mut Vec<RenderOp>, text: &str, rect: DirtyRect, dpi: f32, color: u32, size_px: f32, align: TextAlign) {
    if text.is_empty() || rect.w == 0 || rect.h == 0 || !size_px.is_finite() {
        return;
    }
    if !dpi.is_finite() || dpi <= 0.0 {
        return;
    }
    let text = normalize_glyphs(text);
    if text.is_empty() {
        return;
    }
    let max_size = size_px.min(rect.h as f32).floor();
    if max_size < MIN_FONT_PX {
        return;
    }
    let mut size_px = max_size;
    while size_px >= MIN_FONT_PX && measure_text(&text, size_px) > rect.w as f32 {
        size_px -= 1.0;
    }
    let chosen = if size_px >= MIN_FONT_PX {
        text
    } else {
        size_px = MIN_FONT_PX;
        truncate_with_ellipsis(&text, size_px as u32, rect.w as f32)
    };
    if chosen.is_empty() {
        return;
    }
    let top_y = rect.y as f32 + (rect.h as f32 - size_px) * 0.5;
    push_text_line(ops, &chosen, rect.x, rect.w, top_y, dpi, color, size_px, align);
}

/// Draw up to `max_lines` lines when the rectangle is tall enough, preferring
/// one line, then a full two-line wrap, and finally a min-size truncated wrap.
#[allow(clippy::too_many_arguments)]
fn push_wrapped_text(
    ops: &mut Vec<RenderOp>,
    text: &str,
    rect: DirtyRect,
    dpi: f32,
    color: u32,
    size_px: f32,
    min_px: f32,
    max_lines: usize,
    align: TextAlign,
) {
    if text.is_empty() || rect.w == 0 || rect.h == 0 || !size_px.is_finite() || !dpi.is_finite() || dpi <= 0.0 {
        return;
    }
    let text = normalize_glyphs(text);
    if text.is_empty() {
        return;
    }
    let min_px = min_px.max(MIN_FONT_PX).min(512.0);
    let max_size = size_px.min(rect.h as f32).floor();
    if max_size < min_px {
        return;
    }
    let max_lines = max_lines.max(1);
    let line_pitch = |size: f32| (size * 1.18).ceil();
    let capacity = |size: f32| -> usize {
        let pitch = line_pitch(size);
        (((rect.h as f32 - size).max(0.0) + pitch) / pitch)
            .floor()
            .max(1.0) as usize
    };
    let mut chosen: Option<(f32, Vec<String>)> = None;
    let mut size_px = max_size;
    while size_px >= min_px {
        let line_count = max_lines.min(capacity(size_px));
        if measure_text(&text, size_px) <= rect.w as f32 {
            chosen = Some((size_px, vec![text.clone()]));
            break;
        }
        if line_count >= 2 {
            let (lines, truncated) = wrap_text_lines(&text, size_px as u32, rect.w as f32, line_count);
            if !truncated && !lines.is_empty() {
                chosen = Some((size_px, lines));
                break;
            }
        }
        size_px -= 1.0;
    }
    let (size_px, lines) = match chosen {
        Some(chosen) => chosen,
        None => {
            let size_px = min_px.min(rect.h as f32).floor();
            if size_px < min_px {
                return;
            }
            let line_count = max_lines.min(capacity(size_px));
            let (lines, _) = wrap_text_lines(&text, size_px as u32, rect.w as f32, line_count);
            if lines.is_empty() {
                return;
            }
            (size_px, lines)
        }
    };
    let pitch = line_pitch(size_px);
    let total_h = size_px + (lines.len().saturating_sub(1) as f32) * pitch;
    let start_y = rect.y as f32 + ((rect.h as f32 - total_h) * 0.5).max(0.0);
    for (index, line) in lines.iter().enumerate() {
        let top_y = start_y + index as f32 * pitch;
        push_text_line(ops, line, rect.x, rect.w, top_y, dpi, color, size_px, align);
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use catplay_carplay::album_art::AlbumArtStore;
    use catplay_carplay::call_state::CallStateStore;
    use catplay_carplay::comms_status::CommsStatusStore;
    use catplay_carplay::device_time::DeviceTimeSnapshot;
    use catplay_carplay::now_playing::NowPlayingStore;
    use catplay_carplay::power_status::PowerStatusStore;
    use catplay_carplay::route_guidance::RouteGuidanceStore;
    use catplay_carplay::vehicle_status::{Gear, VehicleDataStore, VehicleDataUpdate};
    use catplay_csm::decoder::CsmPacked;
    use catplay_csm::msg::{
        BatteryChargingState, CallStateUpdate, CallStateUpdateDirection, CallStateUpdateStatus, CommunicationsUpdate,
        CommunicationsUpdateRegistrationStatus, CommunicationsUpdateSignalStrength, DistanceDisplayUnits, ManeuverType, NowPlayingUpdate,
        NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes, PlaybackStatus, PowerUpdate,
        RouteGuidanceManeuverInformation, RouteGuidanceState, RouteGuidanceUpdate,
    };
    use catplay_fb::{Canvas, Renderer};
    use catplay_raster::widget_strip::{WidgetKind, WidgetStripPager};

    use super::*;
    use crate::ui::native_dashboard::theme::DAY_BACKGROUND;
    use crate::widget_album_art::test_support::{synthetic_jpeg_gray, synthetic_jpeg_progressive, synthetic_jpeg_yuv422, synthetic_png};
    use crate::widget_cards::{WidgetCard, WidgetCardContext, format_pager_page};

    const SIDE_800X480: SplitRect = SplitRect {
        x: 600,
        y: 0,
        width: 200,
        height: 480,
    };
    const BOTTOM_800X480: SplitRect = SplitRect {
        x: 0,
        y: 360,
        width: 800,
        height: 120,
    };
    const SIDE_1920X720: SplitRect = SplitRect {
        x: 1440,
        y: 0,
        width: 480,
        height: 720,
    };

    fn populated_context() -> WidgetCardContext {
        let now_playing = NowPlayingStore::new();
        now_playing.apply(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some("Midnight Drive".into()),
                media_item_artist: Some("Synthetic Artist".into()),
                media_item_album_title: Some("Test Album".into()),
                media_item_playback_duration_in_milliseconds: Some(200_000),
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                playback_elapsed_time_in_milliseconds: Some(50_000),
                ..Default::default()
            }),
        });

        let route = RouteGuidanceStore::new();
        route.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::RouteSetARouteIsSet),
            current_road_name: Some("Synthetic Current Road".into()),
            destination_name: Some("Synthetic Destination".into()),
            time_remaining_to_destination: Some(1_800),
            distance_remaining: Some(12_345),
            distance_remaining_display_string: Some("12 km".into()),
            distance_remaining_display_units: Some(DistanceDisplayUnits::Km),
            distance_remaining_to_next_maneuver: Some(450),
            distance_remaining_to_next_maneuver_display_string: Some("450 m".into()),
            distance_remaining_to_next_maneuver_display_units: Some(DistanceDisplayUnits::M),
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16])),
            arrival_battery_level: Some(62_000),
            ..Default::default()
        });
        route.apply_maneuver(&RouteGuidanceManeuverInformation {
            route_guidance_display_component_id: 1,
            index: 1,
            maneuver_description: Some("Turn right".into()),
            maneuver_type: Some(ManeuverType::RightTurnAngleIsBetween45And135Degrees),
            after_maneuver_road_name: Some("Synthetic Next Road".into()),
            ..Default::default()
        });

        let call = CallStateStore::new();
        let _ = call.apply(&CallStateUpdate {
            call_uuid: Some("synthetic-call".into()),
            status: CallStateUpdateStatus::Active,
            direction: Some(CallStateUpdateDirection::Incoming),
            display_name: Some("Synthetic Caller".into()),
            start_timestamp: Some(1_700_000_000),
            ..Default::default()
        });

        let power = PowerStatusStore::new();
        power.apply(&PowerUpdate {
            battery_charge_level: Some(87),
            battery_charging_state: Some(BatteryChargingState::Charging),
            is_external_charger_connected: Some(true),
            charger_voltage: Some(5_000),
            charger_current: Some(1_200),
            ..Default::default()
        });

        let comms = CommsStatusStore::new();
        comms.apply(&CommunicationsUpdate {
            signal_strength: Some(CommunicationsUpdateSignalStrength::Value4Bars),
            registration_status: Some(CommunicationsUpdateRegistrationStatus::RegisteredHome),
            airplane_mode_status: Some(false),
            carrier_name: Some("Test Carrier".into()),
            ..Default::default()
        });

        let vehicle = VehicleDataStore::new();
        vehicle.apply_car(&VehicleDataUpdate {
            parked: Some(false),
            gear: Some(Gear::Drive),
            speed_kph: Some(64.0),
            range_km: Some(310),
            ev_battery_pct: Some(66),
            fuel_pct: Some(40),
            outside_temp_c: Some(12.0),
        });

        WidgetCardContext::new()
            .with_now_playing(now_playing.reader().snapshot())
            .with_route(route.reader().snapshot())
            .with_call(call.reader().snapshot())
            .with_power(power.reader().snapshot())
            .with_comms(comms.reader().snapshot())
            .with_vehicle(vehicle.reader().snapshot())
            .with_device_time(DeviceTimeSnapshot {
                utc: UNIX_EPOCH + Duration::from_secs(1_767_225_600),
                time_zone_offset_minutes: 60,
                daylight_savings_offset_minutes: 0,
            })
            .with_link_connected(true)
            .with_now_unix_secs(1_700_000_010)
            .with_ev_battery_capacity_wh(100_000)
    }

    fn page_for(mode: SplitMode, strip: SplitRect, widgets: &[WidgetKind], page: usize) -> WidgetCardPage {
        let ctx = populated_context();
        let mut pager = WidgetStripPager::new(mode, strip, widgets);
        pager.set_page(page);
        format_pager_page(&pager, &ctx)
    }

    fn render_display(width: u32, height: u32, strip: SplitRect, mode: SplitMode, page: &WidgetCardPage, theme: Theme) -> Vec<u8> {
        let mut renderer = Renderer::new(width as i32, height as i32, 160.0);
        let mut ops = vec![RenderOp::SetBackground { rgba: STRIP_BACKGROUND }];
        theme.apply(&mut ops);
        let mut strip_ops = widget_strip_ops(page, strip, mode, 160.0, theme);
        ops.append(&mut strip_ops);
        renderer.execute(&ops).unwrap();
        Canvas::as_rgba(renderer.framebuffer()).to_vec()
    }

    fn pixel(frame: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y as usize) * width as usize + x as usize) * 4;
        [frame[i], frame[i + 1], frame[i + 2], frame[i + 3]]
    }

    #[test]
    fn renders_night_and_day_at_800x480_side_strip() {
        assert_theme_geometry(800, 480, SIDE_800X480, SplitMode::Side, 0);
    }

    #[test]
    fn renders_night_and_day_at_800x480_bottom_strip() {
        assert_theme_geometry(800, 480, BOTTOM_800X480, SplitMode::Bottom, 1);
    }

    #[test]
    fn renders_night_and_day_at_1920x720_side_strip() {
        assert_theme_geometry(1920, 720, SIDE_1920X720, SplitMode::Side, 1);
    }

    fn assert_theme_geometry(width: u32, height: u32, strip: SplitRect, mode: SplitMode, page_index: usize) {
        let page = page_for(mode, strip, &WidgetKind::ALL, page_index);
        let night = render_display(width, height, strip, mode, &page, Theme::Night);
        let day = render_display(width, height, strip, mode, &page, Theme::Day);
        assert_ne!(night, day, "Day must recolour the strip");

        assert_eq!(pixel(&night, width, 0, 0), STRIP_BACKGROUND.to_be_bytes());
        assert_eq!(pixel(&day, width, 0, 0), DAY_BACKGROUND.to_be_bytes());

        let sample_x = strip.x + strip.width / 2;
        let sample_y = strip.y + strip.height / 4;
        assert_ne!(pixel(&night, width, sample_x, sample_y), STRIP_BACKGROUND.to_be_bytes());
        assert_ne!(pixel(&day, width, sample_x, sample_y), DAY_BACKGROUND.to_be_bytes());

        // Nothing from the strip bleeds into the CarPlay viewport.
        let outside_x = 8;
        let outside_y = 8;
        assert_eq!(pixel(&night, width, outside_x, outside_y), STRIP_BACKGROUND.to_be_bytes());
        assert_eq!(pixel(&day, width, outside_x, outside_y), DAY_BACKGROUND.to_be_bytes());

        let night_ops = widget_strip_ops(&page, strip, mode, 160.0, Theme::Night);
        let day_ops = widget_strip_ops(&page, strip, mode, 160.0, Theme::Day);
        assert!(
            night_ops
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba: 0x214B4BFF, .. }))
        );
        assert!(
            day_ops
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba: 0x9FDDD2FF, .. }))
        );
        assert!(
            night_ops
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba: 0x1A1F21FF, .. }))
        );
        assert!(
            day_ops
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba: 0xF6F8F9FF, .. }))
        );
    }

    #[test]
    fn multi_page_strip_shows_prev_next_and_page_indicator() {
        let page = page_for(SplitMode::Side, SIDE_800X480, &WidgetKind::ALL, 0);
        assert!(page.page_count > 1);
        let ops = widget_strip_ops(&page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night);
        let texts: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                RenderOp::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"Prev"), "{texts:?}");
        assert!(texts.contains(&"Next"), "{texts:?}");
        let indicator = format!("1/{}", page.page_count);
        assert!(texts.contains(&indicator.as_str()), "{texts:?}");

        let single = page_for(SplitMode::Side, SIDE_800X480, &[WidgetKind::Clock, WidgetKind::Link], 0);
        assert_eq!(single.page_count, 1);
        let ops = widget_strip_ops(&single, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night);
        let texts: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                RenderOp::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!texts.contains(&"Prev"), "{texts:?}");
        assert!(!texts.contains(&"Next"), "{texts:?}");
    }

    #[test]
    fn long_secondary_text_wraps_or_truncates_at_legible_min_size() {
        let strip = SplitRect {
            x: 0,
            y: 0,
            width: 200,
            height: 480,
        };
        let page = WidgetCardPage {
            page: 0,
            page_count: 1,
            cards: vec![WidgetCard {
                kind: WidgetKind::Route,
                rect: strip,
                content: WidgetCardContent {
                    title: "Route".into(),
                    primary: "Synthetic Next Road".into(),
                    secondary: "450 m · 12 km · ETA 30 min · EV 62% · via Synthetic Current Road".into(),
                    badge: "→ Turn right".into(),
                    progress: None,
                },
                album_art: None,
            }],
        };
        let ops = widget_strip_ops(&page, strip, SplitMode::Side, 160.0, Theme::Night);
        let secondary_color = TEXT_BODY.swap_bytes() & 0x00FF_FFFF;
        let mut secondary_lines = Vec::new();
        let mut all_texts = Vec::new();
        for op in &ops {
            if let RenderOp::DrawText {
                text, font_size_pt, color, ..
            } = op
            {
                let px = font_size_pt * 160.0 / 72.0;
                assert!(px >= MIN_FONT_PX - 0.01, "text {text:?} rendered at {px}px");
                all_texts.push(text.as_str());
                if *color == secondary_color {
                    secondary_lines.push((text.as_str(), px));
                }
            }
        }
        assert!(!secondary_lines.is_empty(), "{all_texts:?}");
        assert!(secondary_lines.len() <= MAX_SECONDARY_LINES, "{secondary_lines:?}");
        for (text, px) in &secondary_lines {
            assert!(*px >= MIN_SECONDARY_FONT_PX - 0.01, "{text:?} rendered at {px}px");
        }
        let last = secondary_lines.last().unwrap().0;
        assert!(
            secondary_lines.len() == 2 || last.ends_with("..."),
            "long secondary text must wrap or end with ellipsis: {secondary_lines:?}"
        );
        assert!(
            all_texts
                .iter()
                .any(|text| text.starts_with('>') && text.contains("Turn right")),
            "right-turn arrow should use a font-supported ASCII glyph: {all_texts:?}"
        );
        assert!(!all_texts.iter().any(|text| text.contains('→')), "{all_texts:?}");
    }

    #[test]
    fn narrow_200x480_side_strip_renders_legibly() {
        let narrow = SplitRect {
            x: 0,
            y: 0,
            width: 200,
            height: 480,
        };
        let ctx = populated_context();
        let mut pager = WidgetStripPager::new(SplitMode::Side, narrow, &WidgetKind::ALL);
        let mut saw_route_badge = false;
        for page_index in 0..pager.page_count() {
            pager.set_page(page_index);
            let page = format_pager_page(&pager, &ctx);
            let ops = widget_strip_ops(&page, narrow, SplitMode::Side, 160.0, Theme::Night);
            let mut drew_text = false;
            for op in &ops {
                if let RenderOp::DrawText { text, font_size_pt, .. } = op {
                    let px = font_size_pt * 160.0 / 72.0;
                    assert!(px >= MIN_FONT_PX - 0.01, "page {page_index}: {text:?} at {px}px");
                    drew_text = true;
                    assert!(!text.contains('→'), "arrow glyph must be normalized: {text:?}");
                    if text.starts_with('>') && text.contains("Turn right") {
                        saw_route_badge = true;
                    }
                }
            }
            assert!(drew_text, "page {page_index} drew no text");
            let frame = render_display(200, 480, narrow, SplitMode::Side, &page, Theme::Night);
            let bg = STRIP_BACKGROUND.to_be_bytes();
            assert!(frame.chunks_exact(4).any(|p| p != &bg[..]), "page {page_index} must produce ink");
        }
        assert!(saw_route_badge, "route page must show the ASCII right-turn badge");
    }

    #[test]
    fn progress_bar_is_clamped_and_only_drawn_when_present() {
        assert_eq!(progress_fill_width(100, -0.5), 0);
        assert_eq!(progress_fill_width(100, 0.0), 0);
        assert_eq!(progress_fill_width(100, 0.5), 50);
        assert_eq!(progress_fill_width(100, 1.5), 100);
        assert_eq!(progress_fill_width(100, f32::NAN), 0);
        assert_eq!(progress_fill_width(100, f32::INFINITY), 0);

        let strip = SIDE_800X480;
        let card_rect = SplitRect {
            x: 600,
            y: 0,
            width: 200,
            height: 240,
        };
        let page = |progress| WidgetCardPage {
            page: 0,
            page_count: 1,
            cards: vec![WidgetCard {
                kind: WidgetKind::Media,
                rect: card_rect,
                content: WidgetCardContent {
                    title: "Now Playing".into(),
                    primary: "Track".into(),
                    secondary: "Artist".into(),
                    badge: "Playing".into(),
                    progress,
                },
                album_art: None,
            }],
        };
        let ops = widget_strip_ops(&page(Some(2.5)), strip, SplitMode::Side, 160.0, Theme::Night);
        let accent_fills: Vec<DirtyRect> = ops
            .iter()
            .filter_map(|op| match op {
                RenderOp::FillRect { rect, rgba } if *rgba == ACCENT_COLOR => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(accent_fills.len(), 1);
        assert!(accent_fills[0].w > 0 && accent_fills[0].w <= card_rect.width);
        assert!(
            !widget_strip_ops(&page(Some(-2.0)), strip, SplitMode::Side, 160.0, Theme::Night)
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba, .. } if *rgba == ACCENT_COLOR))
        );
        assert!(
            !widget_strip_ops(&page(Some(f32::NAN)), strip, SplitMode::Side, 160.0, Theme::Night)
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba, .. } if *rgba == ACCENT_COLOR))
        );
        assert!(
            !widget_strip_ops(&page(None), strip, SplitMode::Side, 160.0, Theme::Night)
                .iter()
                .any(|op| matches!(op, RenderOp::FillRect { rgba, .. } if *rgba == ACCENT_COLOR))
        );
    }

    #[test]
    fn zero_and_tiny_rects_never_panic() {
        let tiny_rects = [
            SplitRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            SplitRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            SplitRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            SplitRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            SplitRect {
                x: 0,
                y: 0,
                width: 16,
                height: 9,
            },
            SplitRect {
                x: 10,
                y: 10,
                width: 48,
                height: 16,
            },
        ];
        let ctx = populated_context();
        for strip in tiny_rects {
            for mode in [SplitMode::Side, SplitMode::Left, SplitMode::Bottom, SplitMode::Off] {
                let pager = WidgetStripPager::new(mode, strip, &WidgetKind::ALL);
                let page = format_pager_page(&pager, &ctx);
                for theme in [Theme::Night, Theme::Day] {
                    let _ = widget_strip_ops(&page, strip, mode, 160.0, theme);
                    let mut renderer = Renderer::new(32, 32, 160.0);
                    render_widget_strip(&mut renderer, &page, strip, mode, 160.0, theme).unwrap();
                }
            }
        }
        // Hand-built malformed pages: out-of-range card rects, oversize card,
        // bogus page count and zero-size display.
        let malformed = WidgetCardPage {
            page: usize::MAX,
            page_count: usize::MAX,
            cards: vec![
                WidgetCard {
                    kind: WidgetKind::Clock,
                    rect: SplitRect {
                        x: u32::MAX - 2,
                        y: u32::MAX - 2,
                        width: u32::MAX,
                        height: u32::MAX,
                    },
                    content: WidgetCardContent::new("Clock", "12:00", "2027-01-01", "UTC", Some(0.5)),
                    album_art: None,
                },
                WidgetCard {
                    kind: WidgetKind::Battery,
                    rect: SplitRect {
                        x: 0,
                        y: 0,
                        width: 3,
                        height: 3,
                    },
                    content: WidgetCardContent::new("Power", "87%", "On battery", "Charging", Some(0.87)),
                    album_art: None,
                },
            ],
        };
        for theme in [Theme::Night, Theme::Day] {
            let _ = widget_strip_ops(&malformed, SIDE_800X480, SplitMode::Side, 0.0, theme);
            let _ = widget_strip_ops(&malformed, SIDE_800X480, SplitMode::Side, f32::NAN, theme);
            let mut renderer = Renderer::new(0, 0, 160.0);
            render_widget_strip(&mut renderer, &malformed, SIDE_800X480, SplitMode::Side, 160.0, theme).unwrap();
            let mut renderer = Renderer::new(1, 1, 160.0);
            render_widget_strip(&mut renderer, &malformed, SIDE_800X480, SplitMode::Side, 160.0, theme).unwrap();
        }
    }

    fn preview_renderer(width: u32, height: u32, strip: SplitRect, mode: SplitMode, page: &WidgetCardPage, theme: Theme) -> Renderer {
        let mut renderer = Renderer::new(width as i32, height as i32, 160.0);
        let mut ops = vec![RenderOp::SetBackground { rgba: STRIP_BACKGROUND }];
        theme.apply(&mut ops);
        let mut strip_ops = widget_strip_ops(page, strip, mode, 160.0, theme);
        ops.append(&mut strip_ops);
        renderer.execute(&ops).unwrap();
        renderer
    }

    fn export_preview(
        dir: &Path,
        name: &str,
        width: u32,
        height: u32,
        strip: SplitRect,
        mode: SplitMode,
        widgets: &[WidgetKind],
        page: usize,
        theme: Theme,
    ) -> PathBuf {
        let card_page = page_for(mode, strip, widgets, page);
        let renderer = preview_renderer(width, height, strip, mode, &card_page, theme);
        let path = dir.join(name);
        renderer.export_to_disk(path.clone()).unwrap();
        path
    }

    fn context_with_art(bytes: &[u8]) -> WidgetCardContext {
        let store = AlbumArtStore::new();
        let generation = store.begin_track(Some(7));
        let snapshot = store.accept_artwork(7, generation, bytes).unwrap();
        populated_context().with_album_art(snapshot)
    }

    fn page_for_context(mode: SplitMode, strip: SplitRect, widgets: &[WidgetKind], page: usize, ctx: &WidgetCardContext) -> WidgetCardPage {
        let mut pager = WidgetStripPager::new(mode, strip, widgets);
        pager.set_page(page);
        format_pager_page(&pager, ctx)
    }

    #[test]
    fn media_card_renders_album_art_for_png_and_jpeg() {
        let widgets = [WidgetKind::Media, WidgetKind::Clock];
        for bytes in [synthetic_png(48, 32), synthetic_jpeg_gray()] {
            let ctx = context_with_art(&bytes);
            let with_art = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &ctx);
            let media = with_art
                .cards
                .iter()
                .find(|card| card.kind == WidgetKind::Media)
                .expect("media card");
            assert!(media.album_art.is_some());
            let ops = widget_strip_ops(&with_art, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night);
            let blits: Vec<DirtyRect> = ops
                .iter()
                .filter_map(|op| match op {
                    RenderOp::BlitRgba { rect, width, height, .. } => {
                        assert_eq!(*width, ALBUM_ART_THUMBNAIL_EDGE);
                        assert_eq!(*height, ALBUM_ART_THUMBNAIL_EDGE);
                        Some(*rect)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(blits.len(), 1, "only the Media card shows artwork");
            assert!(blits[0].x >= media.rect.x);
            assert!(blits[0].y >= media.rect.y);
            assert!(blits[0].x.saturating_add(blits[0].w) <= media.rect.x.saturating_add(media.rect.width));
            assert!(blits[0].y.saturating_add(blits[0].h) <= media.rect.y.saturating_add(media.rect.height));
            let frame = render_display(800, 480, SIDE_800X480, SplitMode::Side, &with_art, Theme::Night);
            let no_art = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &populated_context());
            let baseline = render_display(800, 480, SIDE_800X480, SplitMode::Side, &no_art, Theme::Night);
            assert_ne!(frame, baseline, "rendered thumbnail must change the Media card pixels");
        }
    }

    #[test]
    fn absent_and_corrupt_art_keep_the_clean_text_card() {
        let widgets = [WidgetKind::Media, WidgetKind::Clock];
        let no_art = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &populated_context());
        let baseline_night = render_display(800, 480, SIDE_800X480, SplitMode::Side, &no_art, Theme::Night);
        let baseline_day = render_display(800, 480, SIDE_800X480, SplitMode::Side, &no_art, Theme::Day);
        assert!(
            !widget_strip_ops(&no_art, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night)
                .iter()
                .any(|op| matches!(op, RenderOp::BlitRgba { .. }))
        );

        let corrupt = context_with_art(&{
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.extend_from_slice(b"SECRET_CORRUPT_ART");
            bytes
        });
        let corrupt_page = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &corrupt);
        assert!(
            !widget_strip_ops(&corrupt_page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night)
                .iter()
                .any(|op| matches!(op, RenderOp::BlitRgba { .. }))
        );
        let corrupt_night = render_display(800, 480, SIDE_800X480, SplitMode::Side, &corrupt_page, Theme::Night);
        let corrupt_day = render_display(800, 480, SIDE_800X480, SplitMode::Side, &corrupt_page, Theme::Day);
        assert_eq!(
            corrupt_night, baseline_night,
            "corrupt art must fall back exactly to the clean card"
        );
        assert_eq!(corrupt_day, baseline_day);
    }

    #[test]
    fn progressive_and_422_jpeg_fall_back_to_the_text_only_card() {
        let widgets = [WidgetKind::Media];
        let baseline_page = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &populated_context());
        let baseline_night = render_display(800, 480, SIDE_800X480, SplitMode::Side, &baseline_page, Theme::Night);
        let baseline_day = render_display(800, 480, SIDE_800X480, SplitMode::Side, &baseline_page, Theme::Day);
        for bytes in [synthetic_jpeg_progressive(), synthetic_jpeg_yuv422()] {
            let ctx = context_with_art(&bytes);
            let page = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &ctx);
            assert!(
                !widget_strip_ops(&page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night)
                    .iter()
                    .any(|op| matches!(op, RenderOp::BlitRgba { .. })),
                "unsupported JPEG sampling must not blit"
            );
            let night = render_display(800, 480, SIDE_800X480, SplitMode::Side, &page, Theme::Night);
            let day = render_display(800, 480, SIDE_800X480, SplitMode::Side, &page, Theme::Day);
            assert_eq!(night, baseline_night);
            assert_eq!(day, baseline_day);
        }
    }

    #[test]
    fn rounded_thumbnail_has_no_square_frame_gap() {
        let widgets = [WidgetKind::Media];
        let ctx = context_with_art(&synthetic_png(48, 48));
        let page = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &ctx);
        let ops = widget_strip_ops(&page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night);
        let blit = ops
            .iter()
            .find_map(|op| match op {
                RenderOp::BlitRgba { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("media card must blit album art");
        assert!(
            !ops.iter().any(|op| matches!(
                op,
                RenderOp::FillRect { rect, rgba } if *rect == blit && *rgba == FRAME_COLOR
            )),
            "no square frame box should sit behind the rounded thumbnail"
        );
        let frame = render_display(800, 480, SIDE_800X480, SplitMode::Side, &page, Theme::Night);
        let corner = pixel(&frame, 800, blit.x, blit.y);
        assert_eq!(
            corner,
            [0x1A, 0x1F, 0x21, 0xFF],
            "rounded corner should blend directly into the Night card colour"
        );
    }

    #[test]
    fn persistent_widget_album_art_cache_decodes_unchanged_art_once() {
        let widgets = [WidgetKind::Media, WidgetKind::Clock];
        let ctx = context_with_art(&synthetic_png(48, 48));
        let page = page_for_context(SplitMode::Side, SIDE_800X480, &widgets, 0, &ctx);
        let mut cache = WidgetAlbumArtCache::new();
        let mut renderer = Renderer::new(800, 480, 160.0);
        render_widget_strip_with_cache(&mut renderer, &page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night, &mut cache).unwrap();
        let first = Canvas::as_rgba(renderer.framebuffer()).to_vec();
        render_widget_strip_with_cache(&mut renderer, &page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night, &mut cache).unwrap();
        assert_eq!(cache.decode_count(), 1, "unchanged art must decode only once");
        assert_eq!(Canvas::as_rgba(renderer.framebuffer()), first.as_slice());
    }

    #[test]
    fn album_art_render_ops_do_not_leak_track_metadata_or_pixels_in_debug() {
        let ctx = context_with_art(&synthetic_png(20, 20));
        let page = page_for_context(SplitMode::Side, SIDE_800X480, &[WidgetKind::Media], 0, &ctx);
        let ops = widget_strip_ops(&page, SIDE_800X480, SplitMode::Side, 160.0, Theme::Night);
        for op in &ops {
            if let RenderOp::BlitRgba { pixels, .. } = op {
                let debug = format!("{op:?}");
                assert!(debug.contains("byte_len"));
                assert!(!debug.contains("SECRET"));
                assert_eq!(pixels.len(), (ALBUM_ART_THUMBNAIL_EDGE * ALBUM_ART_THUMBNAIL_EDGE * 4) as usize);
            }
        }
        let card_debug = format!("{:?}", page);
        assert!(!card_debug.contains("Midnight Drive"));
        assert!(!card_debug.contains("Synthetic Artist"));
        assert!(!card_debug.contains("Test Album"));
    }

    fn export_art_preview(
        dir: &Path,
        name: &str,
        width: u32,
        height: u32,
        strip: SplitRect,
        mode: SplitMode,
        widgets: &[WidgetKind],
        ctx: &WidgetCardContext,
        theme: Theme,
    ) -> PathBuf {
        let card_page = page_for_context(mode, strip, widgets, 0, ctx);
        let renderer = preview_renderer(width, height, strip, mode, &card_page, theme);
        let path = dir.join(name);
        renderer.export_to_disk(path.clone()).unwrap();
        path
    }

    #[test]
    #[ignore = "writes PNG previews to /data/home/CatPlay-previews/Widgets"]
    fn export_album_art_previews() {
        let dir = PathBuf::from("/data/home/CatPlay-previews/Widgets");
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = context_with_art(&synthetic_png(96, 64));
        let widgets = [WidgetKind::Media, WidgetKind::Clock];
        let files = [
            export_art_preview(
                &dir,
                "widgets-album-art-800x480-side-night.png",
                800,
                480,
                SIDE_800X480,
                SplitMode::Side,
                &widgets,
                &ctx,
                Theme::Night,
            ),
            export_art_preview(
                &dir,
                "widgets-album-art-800x480-side-day.png",
                800,
                480,
                SIDE_800X480,
                SplitMode::Side,
                &widgets,
                &ctx,
                Theme::Day,
            ),
            export_art_preview(
                &dir,
                "widgets-album-art-800x480-bottom-day.png",
                800,
                480,
                BOTTOM_800X480,
                SplitMode::Bottom,
                &widgets,
                &ctx,
                Theme::Day,
            ),
            export_art_preview(
                &dir,
                "widgets-album-art-1920x720-side-night.png",
                1920,
                720,
                SIDE_1920X720,
                SplitMode::Side,
                &widgets,
                &ctx,
                Theme::Night,
            ),
        ];
        for path in files {
            assert!(path.is_file(), "missing preview {}", path.display());
            assert!(std::fs::metadata(&path).unwrap().len() > 0);
        }
    }

    #[test]
    #[ignore = "writes PNG previews to /data/home/CatPlay-previews/Widgets"]
    fn export_widget_strip_previews() {
        let dir = PathBuf::from("/data/home/CatPlay-previews/Widgets");
        std::fs::create_dir_all(&dir).unwrap();
        let all = &WidgetKind::ALL;
        let files = [
            export_preview(
                &dir,
                "widgets-800x480-side-night.png",
                800,
                480,
                SIDE_800X480,
                SplitMode::Side,
                all,
                1,
                Theme::Night,
            ),
            export_preview(
                &dir,
                "widgets-800x480-side-day.png",
                800,
                480,
                SIDE_800X480,
                SplitMode::Side,
                all,
                3,
                Theme::Day,
            ),
            export_preview(
                &dir,
                "widgets-800x480-bottom-day.png",
                800,
                480,
                BOTTOM_800X480,
                SplitMode::Bottom,
                all,
                2,
                Theme::Day,
            ),
            export_preview(
                &dir,
                "widgets-1920x720-side-day.png",
                1920,
                720,
                SIDE_1920X720,
                SplitMode::Side,
                all,
                1,
                Theme::Day,
            ),
        ];
        for path in files {
            assert!(path.is_file(), "missing preview {}", path.display());
            assert!(std::fs::metadata(&path).unwrap().len() > 0);
        }
    }
}
