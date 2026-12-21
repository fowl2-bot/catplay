use core::fmt;
use std::{path::PathBuf, time::Instant};

use ab_glyph::InvalidFont;
use image::ImageError;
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

    #[error("Failed to export image: {0}")]
    ImageExportError(ImageError),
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

    pub fn export_to_disk(&mut self, path: PathBuf) -> Result<(), RenderError> {
        self.fb
            .save_surface(path.to_str().unwrap())
            .map_err(RenderError::ImageExportError)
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
                    let px = font_size_pt * self.dpi / 72.0;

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
