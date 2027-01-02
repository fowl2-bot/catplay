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
use crate::widget_cards::{WidgetCard, WidgetCardContent, WidgetCardPage};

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

/// Draw one widget card page into a display strip.
///
/// `strip` is the display-space strip rectangle (for example `200x480` at
/// `x=600` on an `800x480` display, or `800x120` at `y=360` on an `800x480`
/// display). `mode` selects the pagination axis and `theme` applies the Night
/// or Day palette. The returned ops draw only inside `strip`; they never clear
/// the rest of the framebuffer, so the caller can composite a CarPlay viewport
/// behind the strip.
pub fn widget_strip_ops(page: &WidgetCardPage, strip: SplitRect, mode: SplitMode, dpi: f32, theme: Theme) -> Vec<RenderOp> {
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
        draw_card(&mut ops, card, strip, dpi);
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
    let ops = widget_strip_ops(page, strip, mode, dpi, theme);
    renderer.execute(&ops)
}

fn draw_card(ops: &mut Vec<RenderOp>, card: &WidgetCard, strip: SplitRect, dpi: f32) {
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
    draw_card_content(ops, &card.content, content, dpi);
}

fn draw_card_content(ops: &mut Vec<RenderOp>, content: &WidgetCardContent, rect: DirtyRect, dpi: f32) {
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
        let header_h = ((text_h * 18) / 100).max(1);
        let header_y = y;
        let primary_h = ((text_h * 34) / 100).max(1);
        let primary_y = header_y.saturating_add(header_h).saturating_add(gap);
        let primary_h = primary_h.min(end_y.saturating_sub(primary_y));
        let secondary_h = ((text_h * 24) / 100).max(1);
        let secondary_y = primary_y.saturating_add(primary_h).saturating_add(gap);
        let secondary_h = secondary_h.min(end_y.saturating_sub(secondary_y));

        draw_card_header(ops, content, x, header_y, w, header_h, gap, dpi);

        if primary_h >= 3 && !content.primary.is_empty() {
            let primary_px = ((w as f32 * 0.16).min(primary_h as f32 * 0.82)).clamp(6.0, 30.0);
            push_text(
                ops,
                &content.primary,
                DirtyRect {
                    x,
                    y: primary_y,
                    w,
                    h: primary_h,
                },
                dpi,
                TEXT_BRIGHT,
                primary_px,
                TextAlign::Left,
            );
        }
        if secondary_h >= 3 && !content.secondary.is_empty() {
            let secondary_px = ((w as f32 * 0.12).min(secondary_h as f32 * 0.82)).clamp(6.0, 18.0);
            push_text(
                ops,
                &content.secondary,
                DirtyRect {
                    x,
                    y: secondary_y,
                    w,
                    h: secondary_h,
                },
                dpi,
                TEXT_BODY,
                secondary_px,
                TextAlign::Left,
            );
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

#[allow(clippy::too_many_arguments)]
fn draw_card_header(ops: &mut Vec<RenderOp>, content: &WidgetCardContent, x: u32, y: u32, w: u32, header_h: u32, gap: u32, dpi: f32) {
    if header_h < 3 || w == 0 {
        return;
    }
    let title_px = (header_h as f32 * 0.72).clamp(6.0, 18.0);
    let badge_px = (header_h as f32 * 0.60).clamp(5.0, 14.0);
    let mut title_w = w;
    if !content.badge.is_empty() && header_h >= 6 && w >= 24 {
        let measured = measure_text(&content.badge, badge_px);
        let badge_pad = (badge_px * 0.45).round().clamp(2.0, 6.0) as u32;
        let desired = measured.ceil().max(0.0) as u32;
        let desired = desired.saturating_add(badge_pad.saturating_mul(2));
        let max_badge = (w * 3 / 5).max(1);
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
                &content.badge,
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
    let size_px = ((text_rect.h as f32 * 0.72).min(text_rect.w as f32 * 0.24)).clamp(6.0, 18.0);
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

/// Draw one line vertically centered in `rect`, shrinking it only if its
/// measured width would not fit.
fn push_text(ops: &mut Vec<RenderOp>, text: &str, rect: DirtyRect, dpi: f32, color: u32, size_px: f32, align: TextAlign) {
    if text.is_empty() || rect.w == 0 || rect.h == 0 || !size_px.is_finite() || size_px < 1.0 {
        return;
    }
    if !dpi.is_finite() || dpi <= 0.0 {
        return;
    }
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
            // FontRenderer adds the ascent to this y coordinate, so half the
            // size above the midpoint centers the glyphs in the row.
            y: Unit::Px(rect.y as f32 + (rect.h as f32 - size_px) * 0.5),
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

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
