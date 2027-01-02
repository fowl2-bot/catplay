use core::fmt;
use std::{path::PathBuf, sync::Arc, time::Instant};

use ab_glyph::InvalidFont;
use log::{debug, warn};

use crate::{Anchor, AssetCache, AssetCacheError, Canvas, DirtyRect, Surface, TextAlign, UiRect, resolve_rect};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetType {
    Image,
    Font,
}

#[derive(Clone, PartialEq)]
pub enum RenderOp {
    SetBackground {
        rgba: u32,
    },

    FillRect {
        rect: DirtyRect,
        rgba: u32,
    },

    LoadAsset {
        id: String,
        path: PathBuf,
        asset_type: AssetType,
    },
    ReleaseAsset {
        id: String,
    },
    ReleaseFont {
        id: String,
    },

    LoadAssetConst {
        id: &'static str,
        buf: &'static [u8],
        asset_type: AssetType,
    },

    BlitAsset {
        id: String,
        rect: UiRect,
    },

    /// Draw tightly packed, straight RGBA8 pixels (`width * height * 4` bytes)
    /// scaled into `rect` and alpha-composited over the framebuffer. The
    /// renderer validates the buffer length and clips to the framebuffer.
    BlitRgba {
        rect: DirtyRect,
        width: u32,
        height: u32,
        pixels: Arc<[u8]>,
    },

    SetTextColor {
        argb: u32,
    },

    DrawText {
        text: String,
        rect: UiRect,

        align: TextAlign,
        font_id: String,
        font_size_pt: f32,
        color: u32, // 0xRRGGBBAA
    },
}

impl fmt::Debug for RenderOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetBackground { rgba } => f.debug_struct("SetBackground").field("rgba", rgba).finish(),
            Self::FillRect { rect, rgba } => f
                .debug_struct("FillRect")
                .field("rect", rect)
                .field("rgba", rgba)
                .finish(),
            Self::LoadAsset { id, path, asset_type } => f
                .debug_struct("LoadAsset")
                .field("id", id)
                .field("path", path)
                .field("asset_type", asset_type)
                .finish(),
            Self::LoadAssetConst { id, asset_type, .. } => f
                .debug_struct("LoadAssetConst")
                .field("id", id)
                .field("asset_type", asset_type)
                .finish(),
            Self::BlitAsset { id, rect } => f
                .debug_struct("BlitAsset")
                .field("id", id)
                .field("rect", rect)
                .finish(),
            Self::BlitRgba {
                rect,
                width,
                height,
                pixels,
            } => f
                .debug_struct("BlitRgba")
                .field("rect", rect)
                .field("width", width)
                .field("height", height)
                .field("byte_len", &pixels.len())
                .finish(),
            Self::SetTextColor { argb } => f.debug_struct("SetTextColor").field("argb", argb).finish(),
            Self::DrawText {
                text,
                rect,
                align,
                font_id,
                font_size_pt,
                color,
            } => f
                .debug_struct("DrawText")
                .field("text_len", &text.len())
                .field("rect", rect)
                .field("align", align)
                .field("font_id", font_id)
                .field("font_size_pt", font_size_pt)
                .field("color", color)
                .finish(),
            Self::ReleaseAsset { id } => f.debug_struct("ReleaseAsset").field("id", id).finish(),
            Self::ReleaseFont { id } => f.debug_struct("ReleaseFont").field("id", id).finish(),
        }
    }
}

/// Widest a single line of text may get, as a fraction of the screen width.
const TEXT_MAX_SCREEN_FRACTION: f32 = 0.95;

pub struct Renderer {
    fb: Surface,
    dpi: f32,
    assets: AssetCache,

    current_text_rgb: u32,
}

#[derive(thiserror::Error, Debug)]
pub enum RenderError {
    #[error("Invalid font: {0}")]
    InvalidFont(#[from] InvalidFont),
    #[error("Invalid RGBA buffer")]
    InvalidRgba,
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
    #[error("Unknown font: {0}")]
    UnknownFont(String),
    #[error("Unknown asset: {0}")]
    UnknownAsset(String),
    #[error("Assets caching error: {0}")]
    AssetsCache(#[from] AssetCacheError),
    #[error("No font selected")]
    NoFontSelected,

    #[cfg(feature = "export")]
    #[error("Failed to export image: {0}")]
    ImageExportError(#[from] crate::SurfaceSaveError),
}

impl Renderer {
    pub fn new(width: i32, height: i32, dpi: f32) -> Self {
        Self {
            fb: Surface::new(width, height),
            dpi,
            assets: AssetCache::new(),
            current_text_rgb: 0,
        }
    }

    pub fn reset(&mut self, width: i32, height: i32, dpi: f32) {
        self.dpi = dpi;
        self.fb = Surface::new(width, height);
    }

    /// Drop cached decoded assets so a subsequent `LoadAssetConst` can replace
    /// one with the same id (for example a theme-specific logo).
    pub fn clear_assets(&mut self) {
        self.assets.clear();
    }

    #[cfg(feature = "export")]
    pub fn export_to_disk(&self, path: PathBuf) -> Result<(), RenderError> {
        self.fb.save_surface(path)?;
        Ok(())
    }

    pub fn execute(&mut self, ops: &[RenderOp]) -> Result<(), RenderError> {
        for op in ops {
            let start = Instant::now();
            match op {
                RenderOp::SetBackground { rgba } => {
                    Canvas::fill(&mut self.fb, *rgba);

                    let dirty = DirtyRect {
                        x: 0,
                        y: 0,
                        w: self.fb.width as _,
                        h: self.fb.height as _,
                    };
                    debug!("Background dirty: {dirty:?}");
                    self.fb.add_dirty(dirty);
                }
                RenderOp::FillRect { rect, rgba } => {
                    let width = self.fb.width.max(0) as u32;
                    let height = self.fb.height.max(0) as u32;
                    let x = rect.x.min(width);
                    let y = rect.y.min(height);
                    let right = rect.x.saturating_add(rect.w).min(width);
                    let bottom = rect.y.saturating_add(rect.h).min(height);
                    if right > x && bottom > y {
                        let pixel = rgba8_to_raster_pixel(*rgba);
                        for row in self
                            .fb
                            .as_rgba_u32()
                            .chunks_exact_mut(width as usize)
                            .skip(y as usize)
                            .take((bottom - y) as usize)
                        {
                            row[x as usize..right as usize].fill(pixel);
                        }
                        self.fb.add_dirty(DirtyRect {
                            x,
                            y,
                            w: right - x,
                            h: bottom - y,
                        });
                    }
                }
                RenderOp::LoadAsset { id, path, asset_type } => match asset_type {
                    AssetType::Image => {
                        self.assets.load(id.clone(), path)?;
                    }
                    AssetType::Font => {
                        self.assets.load_font(id.clone(), std::fs::read(path)?)?;
                    }
                },
                RenderOp::LoadAssetConst { id, buf, asset_type } => match asset_type {
                    AssetType::Image => {
                        self.assets.load_buf((*id).into(), buf)?;
                    }
                    AssetType::Font => {
                        self.assets.load_font((*id).into(), (*buf).into())?;
                    }
                },
                RenderOp::BlitAsset { id, rect } => {
                    let rect = resolve_rect(*rect, self.fb.width, self.fb.height, self.dpi);
                    let asset = self.assets.get_scaled(id.clone(), rect.w, rect.h)?;
                    Canvas::blit(&mut self.fb, asset, rect.x, rect.y, rect.w, rect.h);

                    debug!("Blit asset dirty: {rect:?}");
                    self.fb.add_dirty(rect);
                }
                RenderOp::BlitRgba {
                    rect,
                    width,
                    height,
                    pixels,
                } => {
                    let expected = (*width as usize)
                        .checked_mul(*height as usize)
                        .and_then(|n| n.checked_mul(4));
                    if expected != Some(pixels.len()) || *width == 0 || *height == 0 {
                        return Err(RenderError::InvalidRgba);
                    }
                    blend_rgba_scaled(&mut self.fb, *rect, *width, *height, pixels)?;
                }
                RenderOp::SetTextColor { argb } => {
                    self.current_text_rgb = *argb;
                    self.fb.set_pen_color(*argb);
                }
                RenderOp::DrawText {
                    text,
                    rect,
                    align,
                    font_id,
                    font_size_pt,
                    color,
                } => {
                    let r = resolve_rect(*rect, self.fb.width, self.fb.height, self.dpi);
                    let (rx, ry, rw, rh) = (r.x, r.y, r.w, r.h);
                    let mut px = font_size_pt * self.dpi / 72.0;

                    // Shrink text that would overflow the screen so that long
                    // strings (for example the pairing prompt with a long device
                    // name) stay fully readable. Text that already fits keeps its
                    // original size.
                    let max_w = self.fb.width as f32 * TEXT_MAX_SCREEN_FRACTION;
                    if max_w > 0.0 {
                        let measured = self
                            .assets
                            .load_font_scale((*font_id).clone(), px.round() as _)?
                            .measure_text_width(text);
                        if measured > max_w {
                            px = (px.round() * max_w / measured).floor().max(1.0);
                        }
                    }

                    let font_renderer = self
                        .assets
                        .load_font_scale((*font_id).clone(), px.round() as _)?;

                    self.fb.set_pen_color(*color);

                    let (mut pen_x, baseline_y) = match rect.anchor {
                        Anchor::BaselineLeft => (rx as f32, ry as f32),
                        Anchor::BaselineCenter => (rx as f32 + rw as f32 / 2.0, ry as f32),
                        Anchor::BaselineRight => (rx as f32 + rw as f32, ry as f32),
                        _ => (rx as f32 + rw as f32 / 2.0, ry as f32 + rh as f32 / 2.0),
                    };

                    match align {
                        TextAlign::Left => {}
                        TextAlign::Center => {
                            let tw = font_renderer.measure_text_width(text);
                            pen_x -= tw / 2.0;
                        }
                        TextAlign::Right => {
                            let tw = font_renderer.measure_text_width(text);
                            pen_x -= tw;
                        }
                    }

                    let dirty = font_renderer.draw_text(&mut self.fb, pen_x, baseline_y, text);
                    if let Some(dirty) = dirty {
                        debug!("Text dirty: {dirty:?}");
                        self.fb.add_dirty(dirty);
                    }
                }
                RenderOp::ReleaseAsset { id } => self.assets.release_img(id),
                RenderOp::ReleaseFont { id } => self.assets.release_font(id),
            }

            warn!("Finished OP {op:?} in {:?}", Instant::now() - start);
        }

        Ok(())
    }

    pub fn framebuffer(&mut self) -> &mut Surface {
        &mut self.fb
    }
}

fn blend_rgba_scaled(fb: &mut Surface, rect: DirtyRect, src_w: u32, src_h: u32, pixels: &[u8]) -> Result<(), RenderError> {
    let fb_w = fb.width.max(0) as u32;
    let fb_h = fb.height.max(0) as u32;
    let left = rect.x.min(fb_w);
    let top = rect.y.min(fb_h);
    let right = rect.x.saturating_add(rect.w).min(fb_w);
    let bottom = rect.y.saturating_add(rect.h).min(fb_h);
    if right <= left || bottom <= top || rect.w == 0 || rect.h == 0 || src_w == 0 || src_h == 0 {
        return Ok(());
    }

    // Sample source pixels at destination centers with bilinear filtering.
    let src_w_f = src_w as f32;
    let src_h_f = src_h as f32;
    let dst_w_f = rect.w as f32;
    let dst_h_f = rect.h as f32;
    let max_x = src_w.saturating_sub(1);
    let max_y = src_h.saturating_sub(1);
    let width = fb_w as usize;
    let framebuffer = fb.as_rgba();

    for y in top..bottom {
        let fy = ((y - rect.y) as f32 + 0.5) * src_h_f / dst_h_f - 0.5;
        let fy = if fy.is_finite() { fy.clamp(0.0, max_y as f32) } else { 0.0 };
        let y0 = (fy.floor() as usize).min(max_y as usize);
        let y1 = (y0 + 1).min(max_y as usize);
        let ty = fy - y0 as f32;
        for x in left..right {
            let fx = ((x - rect.x) as f32 + 0.5) * src_w_f / dst_w_f - 0.5;
            let fx = if fx.is_finite() { fx.clamp(0.0, max_x as f32) } else { 0.0 };
            let x0 = (fx.floor() as usize).min(max_x as usize);
            let x1 = (x0 + 1).min(max_x as usize);
            let tx = fx - x0 as f32;

            let mut rgba = [0u8; 4];
            for channel in 0..4 {
                let p00 = sample_channel(pixels, src_w as usize, x0, y0, channel);
                let p10 = sample_channel(pixels, src_w as usize, x1, y0, channel);
                let p01 = sample_channel(pixels, src_w as usize, x0, y1, channel);
                let p11 = sample_channel(pixels, src_w as usize, x1, y1, channel);
                let top_val = p00 as f32 + (p10 as f32 - p00 as f32) * tx;
                let bot_val = p01 as f32 + (p11 as f32 - p01 as f32) * tx;
                rgba[channel] = (top_val + (bot_val - top_val) * ty)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }

            let src_a = rgba[3] as u32;
            if src_a == 0 {
                continue;
            }
            let index = ((y as usize) * width + x as usize) * 4;
            let Some(dst) = framebuffer.get_mut(index..index.saturating_add(4)) else {
                continue;
            };
            if src_a == 255 {
                dst.copy_from_slice(&rgba);
                continue;
            }
            let inv = 255 - src_a;
            let dst_a = dst[3] as u32;
            let out_a = src_a + (dst_a * inv + 127) / 255;
            let out_a = out_a.min(255);
            for channel in 0..3 {
                let blended = (rgba[channel] as u32 * src_a + dst[channel] as u32 * inv + 127) / 255;
                dst[channel] = blended.min(255) as u8;
            }
            dst[3] = out_a as u8;
        }
    }
    fb.add_dirty(DirtyRect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    });
    Ok(())
}

#[inline(always)]
fn sample_channel(pixels: &[u8], stride: usize, x: usize, y: usize, channel: usize) -> u8 {
    let index = y
        .saturating_mul(stride)
        .saturating_add(x)
        .saturating_mul(4)
        .saturating_add(channel);
    pixels.get(index).copied().map_or(0, |value| value)
}

/// Convert non-premultiplied RGBA (`r << 24 | g << 16 | b << 8 | a`) into the
/// premultiplied little-endian pixel word used by the raster canvas.
#[inline(always)]
fn rgba8_to_raster_pixel(rgba: u32) -> u32 {
    let r = ((rgba >> 24) & 0xFF) as u8;
    let g = ((rgba >> 16) & 0xFF) as u8;
    let b = ((rgba >> 8) & 0xFF) as u8;
    let a = (rgba & 0xFF) as u8;

    let premultiply = |channel: u8| (((channel as u16) * (a as u16) + 127) / 255) as u8;
    u32::from_le_bytes([premultiply(r), premultiply(g), premultiply(b), a])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Unit;

    const FONT: &[u8] = include_bytes!("../../catplay_c2a/assets/Exo2-Light.otf");

    /// Renders `text` the way the overlay does (30 pt, centered, 700 dp box) on a
    /// `width` x 200 screen at 160 dpi and returns the first and last columns with
    /// text ink.
    fn ink_columns(width: i32, text: &str) -> (usize, usize) {
        let mut renderer = Renderer::new(width, 200, 160.0);
        renderer
            .execute(&[
                RenderOp::SetBackground { rgba: 0xFF000000 },
                RenderOp::LoadAssetConst {
                    id: "font",
                    buf: FONT,
                    asset_type: AssetType::Font,
                },
                RenderOp::DrawText {
                    text: text.into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.3),
                        w: Unit::Percent(0.9),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: "font".into(),
                    font_size_pt: 30.0,
                    color: 0xFFFFFFFF,
                },
            ])
            .unwrap();

        let fb = renderer.framebuffer();
        let bg = Canvas::rgba_u32(fb)[0];
        let w = fb.width as usize;
        let mut min = usize::MAX;
        let mut max = 0;
        for y in 0..fb.height as usize {
            for x in 0..w {
                if fb.rgba_u32()[y * w + x] != bg {
                    min = min.min(x);
                    max = max.max(x);
                }
            }
        }
        assert_ne!(min, usize::MAX, "text must produce ink");
        (min, max)
    }

    #[test]
    fn text_wider_than_screen_is_shrunk_to_fit() {
        let wide = "Press any key to pair: iPhone van Bas with a long name | 459608";
        for width in [240, 480, 800] {
            let (min, max) = ink_columns(width, wide);
            assert!(min >= 1, "text starts outside left edge on {width}px screen: {min}");
            assert!(max + 1 < width as usize, "text runs past right edge on {width}px screen: {max}");
            let max_ink = (width as f32 * TEXT_MAX_SCREEN_FRACTION).ceil() as usize + 2;
            assert!(
                max - min + 1 <= max_ink,
                "ink width {} exceeds {} on {width}px screen",
                max - min + 1,
                max_ink
            );
        }
    }

    #[test]
    fn text_that_fits_keeps_its_size() {
        let small = "Hi";
        let (min_800, max_800) = ink_columns(800, small);
        let (min_1600, max_1600) = ink_columns(1600, small);
        assert_eq!(max_800 - min_800, max_1600 - min_1600);
        assert!(max_800 - min_800 < 200);
    }
}
