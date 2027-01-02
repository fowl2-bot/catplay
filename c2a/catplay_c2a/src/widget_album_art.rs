//! Bounded decode and thumbnail cache for native widget album art.
//!
//! The source is the in-memory [`AlbumArtSnapshot`] produced by
//! `catplay_carplay::album_art::AlbumArtStore`. Nothing here touches the
//! filesystem, allocates a 64-bit atomic, logs artwork bytes or logs track
//! metadata. JPEG payloads are decoded with the workspace `catplay_jpeg`
//! decoder and PNG payloads through `catplay_fb`'s in-memory PNG path, after a
//! strict header check bounds source dimensions to
//! [`MAX_ALBUM_ART_SOURCE_DIMENSION`] and decode allocations to
//! [`MAX_ALBUM_ART_DECODE_BYTES`].
//!
//! One bounded [`AlbumArtThumbnail`] is cached for the most recently rendered
//! snapshot. Cache hits require the `(generation, transfer_id, byte_len, mime)`
//! key plus byte pointer identity or byte equality, so an unchanged image is
//! decoded once. Decode failures are cached too, making corrupt artwork a
//! steady calm fallback instead of repeated work every frame.

use std::cell::RefCell;
use std::fmt;
use std::sync::Arc;

use catplay_carplay::album_art::{AlbumArtSnapshot, MAX_ARTWORK_BYTES};
use catplay_fb::{AssetCache, Canvas};

/// Largest accepted source edge (pixels) before decoding.
pub const MAX_ALBUM_ART_SOURCE_DIMENSION: u32 = 1024;
/// Largest accepted source pixel count (`1024 * 1024`).
pub const MAX_ALBUM_ART_SOURCE_PIXELS: u64 = 1024 * 1024;
/// Largest accepted decoded RGBA allocation (`1024 * 1024 * 4` bytes, 4 MiB).
pub const MAX_ALBUM_ART_DECODE_BYTES: u64 = MAX_ALBUM_ART_SOURCE_PIXELS * 4;
/// Cached square thumbnail edge. Large enough for the largest widget card
/// layout. A cached entry holds at most the 256 KiB source snapshot plus this
/// 192x192 RGBA thumbnail (~144 KiB): about 400 KiB worst-case.
pub const ALBUM_ART_THUMBNAIL_EDGE: u32 = 192;

const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];
const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
const DECODE_ASSET_ID: &str = "album-art-thumbnail";

/// Square, aspect-filled RGBA8 thumbnail with rounded-corner alpha mask.
#[derive(Clone, PartialEq, Eq)]
pub struct AlbumArtThumbnail {
    edge: u32,
    pixels: Arc<[u8]>,
}

impl AlbumArtThumbnail {
    pub fn edge(&self) -> u32 {
        self.edge
    }

    /// Tightly packed straight RGBA8 pixels (`edge * edge * 4` bytes).
    pub fn rgba(&self) -> &[u8] {
        &self.pixels
    }

    pub(crate) fn pixels_arc(&self) -> Arc<[u8]> {
        self.pixels.clone()
    }
}

impl fmt::Debug for AlbumArtThumbnail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlbumArtThumbnail")
            .field("edge", &self.edge)
            .field("byte_len", &self.pixels.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeError {
    TooLarge,
    UnsupportedMime,
    InvalidHeader,
    UnsupportedJpegSubsampling,
    DimensionLimit,
    DecodeFailed,
}

/// Bounded single-entry cache for decoded album art thumbnails.
#[derive(Default)]
pub struct AlbumArtCache {
    last: Option<CacheEntry>,
    decode_count: usize,
}

struct CacheEntry {
    generation: u64,
    transfer_id: u8,
    byte_len: usize,
    mime: &'static str,
    bytes_ptr: usize,
    snapshot: AlbumArtSnapshot,
    thumbnail: Option<Arc<AlbumArtThumbnail>>,
}

impl AlbumArtCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of decode attempts made by this cache (including failed ones).
    /// Exposed so tests can prove unchanged artwork is decoded only once.
    pub fn decode_count(&self) -> usize {
        self.decode_count
    }

    /// Return the cached thumbnail for `snapshot`, decoding only when the key
    /// or artwork bytes changed. Failed decodes are cached as `None`.
    pub fn thumbnail(&mut self, snapshot: &AlbumArtSnapshot) -> Option<Arc<AlbumArtThumbnail>> {
        let bytes = snapshot.bytes();
        let bytes_ptr = bytes.as_ptr() as usize;
        if let Some(entry) = self.last.as_ref() {
            let key_matches = entry.generation == snapshot.generation()
                && entry.transfer_id == snapshot.transfer_id()
                && entry.byte_len == bytes.len()
                && entry.mime == snapshot.mime();
            if key_matches && (entry.bytes_ptr == bytes_ptr || entry.snapshot.bytes() == bytes) {
                return entry.thumbnail.clone();
            }
        }

        self.decode_count = self.decode_count.saturating_add(1);
        let thumbnail = decode_thumbnail(snapshot).ok().map(Arc::new);
        self.last = Some(CacheEntry {
            generation: snapshot.generation(),
            transfer_id: snapshot.transfer_id(),
            byte_len: bytes.len(),
            mime: snapshot.mime(),
            bytes_ptr,
            snapshot: snapshot.clone(),
            thumbnail: thumbnail.clone(),
        });
        thumbnail
    }
}

impl fmt::Debug for AlbumArtCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlbumArtCache")
            .field("has_entry", &self.last.is_some())
            .field("decode_count", &self.decode_count)
            .finish()
    }
}

/// Persistent render-session cache for decoded widget album art.
///
/// The native renderer keeps one of these for its whole lifetime so every
/// active widget strip reuses the same single-entry cache across frames.
/// Unchanged artwork is decoded once; failed decodes are cached too.
#[derive(Default)]
pub struct WidgetAlbumArtCache {
    inner: AlbumArtCache,
}

impl WidgetAlbumArtCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of decode attempts made by this cache (including failed ones).
    pub fn decode_count(&self) -> usize {
        self.inner.decode_count()
    }

    /// Return the cached thumbnail for `snapshot`, decoding only on a miss.
    pub fn thumbnail(&mut self, snapshot: &AlbumArtSnapshot) -> Option<Arc<AlbumArtThumbnail>> {
        self.inner.thumbnail(snapshot)
    }
}

impl fmt::Debug for WidgetAlbumArtCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WidgetAlbumArtCache")
            .field("has_entry", &self.inner.last.is_some())
            .field("decode_count", &self.inner.decode_count)
            .finish()
    }
}

thread_local! {
    static GLOBAL_ALBUM_ART_CACHE: RefCell<WidgetAlbumArtCache> = RefCell::new(WidgetAlbumArtCache::new());
}

/// Run `f` with the render-thread fallback cache. Production renderers hold a
/// persistent [`WidgetAlbumArtCache`] in the session; this fallback keeps the
/// standalone `widget_strip_ops`/`render_widget_strip` helpers usable for
/// previews and tests.
pub fn with_global_album_art_cache<R>(f: impl FnOnce(&mut WidgetAlbumArtCache) -> R) -> R {
    GLOBAL_ALBUM_ART_CACHE.with(|cache| match cache.try_borrow_mut() {
        Ok(mut cache) => f(&mut cache),
        Err(_) => f(&mut WidgetAlbumArtCache::new()),
    })
}

/// Render-thread cache lookup used by `widget_strip_render`.
pub fn cached_album_art_thumbnail(snapshot: &AlbumArtSnapshot) -> Option<Arc<AlbumArtThumbnail>> {
    with_global_album_art_cache(|cache| cache.thumbnail(snapshot))
}

fn decode_thumbnail(snapshot: &AlbumArtSnapshot) -> Result<AlbumArtThumbnail, DecodeError> {
    let bytes = snapshot.bytes();
    if bytes.is_empty() {
        return Err(DecodeError::InvalidHeader);
    }
    if bytes.len() > MAX_ARTWORK_BYTES {
        return Err(DecodeError::TooLarge);
    }
    let (width, height) = match snapshot.mime() {
        "image/jpeg" => {
            if !bytes.starts_with(&JPEG_MAGIC) {
                return Err(DecodeError::InvalidHeader);
            }
            let info = jpeg_info(bytes).ok_or(DecodeError::InvalidHeader)?;
            if !info.supported_subsampling {
                return Err(DecodeError::UnsupportedJpegSubsampling);
            }
            (info.width, info.height)
        }
        "image/png" => {
            if !bytes.starts_with(&PNG_MAGIC) {
                return Err(DecodeError::InvalidHeader);
            }
            png_dimensions(bytes).ok_or(DecodeError::InvalidHeader)?
        }
        _ => return Err(DecodeError::UnsupportedMime),
    };
    validate_dimensions(width, height)?;

    let mut assets = AssetCache::new();
    assets
        .load_buf(String::from(DECODE_ASSET_ID), bytes)
        .map_err(|_| DecodeError::DecodeFailed)?;
    let surface = assets
        .get_scaled(String::from(DECODE_ASSET_ID), width, height)
        .map_err(|_| DecodeError::DecodeFailed)?;
    if surface.width <= 0 || surface.height <= 0 {
        return Err(DecodeError::DecodeFailed);
    }
    let width = surface.width as u32;
    let height = surface.height as u32;
    validate_dimensions(width, height)?;
    let rgba = surface.rgba();
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(DecodeError::DimensionLimit)?;
    if rgba.len() != expected {
        return Err(DecodeError::DecodeFailed);
    }
    build_thumbnail(rgba, width, height, ALBUM_ART_THUMBNAIL_EDGE).ok_or(DecodeError::DecodeFailed)
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidHeader);
    }
    if width > MAX_ALBUM_ART_SOURCE_DIMENSION || height > MAX_ALBUM_ART_SOURCE_DIMENSION {
        return Err(DecodeError::DimensionLimit);
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(DecodeError::DimensionLimit)?;
    if pixels > MAX_ALBUM_ART_SOURCE_PIXELS {
        return Err(DecodeError::DimensionLimit);
    }
    let bytes = pixels.checked_mul(4).ok_or(DecodeError::DimensionLimit)?;
    if bytes > MAX_ALBUM_ART_DECODE_BYTES {
        return Err(DecodeError::DimensionLimit);
    }
    Ok(())
}

struct JpegInfo {
    width: u32,
    height: u32,
    supported_subsampling: bool,
}

/// Probe just enough JPEG markers to read SOF dimensions and sampling without
/// allocating. Baseline 8-bit grayscale, 4:4:4 and 4:2:0 are accepted; SOF1,
/// progressive SOF2 and other sampling layouts are reported as unsupported so
/// the caller can fall back to the text-only card without logging or decoding.
fn jpeg_info(bytes: &[u8]) -> Option<JpegInfo> {
    if !bytes.starts_with(&JPEG_MAGIC) {
        return None;
    }
    let mut pos = 2usize;
    loop {
        if bytes.get(pos) != Some(&0xFF) {
            return None;
        }
        while bytes.get(pos) == Some(&0xFF) {
            pos = pos.checked_add(1)?;
        }
        let marker = *bytes.get(pos)?;
        pos = pos.checked_add(1)?;
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let high = *bytes.get(pos)?;
        let low = *bytes.get(pos.checked_add(1)?)?;
        let len = usize::from(u16::from_be_bytes([high, low]));
        if len < 2 {
            return None;
        }
        let end = pos.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        if matches!(marker, 0xC0..=0xC2) {
            let payload = bytes.get(pos.checked_add(2)?..end)?;
            if payload.len() < 6 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
            let width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
            let supported_subsampling = marker == 0xC0 && payload[0] == 8 && jpeg_sampling_supported(payload);
            return Some(JpegInfo {
                width,
                height,
                supported_subsampling,
            });
        }
        pos = end;
    }
}

/// `catplay_jpeg` decodes baseline 8-bit grayscale and YCbCr in 4:4:4 or 4:2:0.
fn jpeg_sampling_supported(payload: &[u8]) -> bool {
    let Some(&count) = payload.get(5) else {
        return false;
    };
    let components = usize::from(count);
    if components != 1 && components != 3 {
        return false;
    }
    if payload.len() < 6 + components.saturating_mul(3) {
        return false;
    }
    if components == 1 {
        return true;
    }
    let sampling = |index: usize| {
        let offset = 6 + index * 3;
        let value = payload.get(offset + 1).copied().unwrap_or(0);
        (value >> 4, value & 0x0F)
    };
    let luma = sampling(0);
    (luma == (1, 1) || luma == (2, 2)) && (1..components).all(|index| sampling(index) == (1, 1))
}

#[cfg(test)]
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    jpeg_info(bytes).map(|info| (info.width, info.height))
}

/// Probe the PNG signature and IHDR dimensions without allocating.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(&PNG_MAGIC) || bytes.len() < 24 {
        return None;
    }
    let length = u32::from_be_bytes(bytes.get(8..12)?.try_into().ok()?);
    if length != 13 || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
    let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
    Some((width, height))
}

/// Center-crop (aspect fill), area-downscale and round the corners of an
/// RGBA8 source image into a square thumbnail.
fn build_thumbnail(src: &[u8], src_w: u32, src_h: u32, edge: u32) -> Option<AlbumArtThumbnail> {
    if edge == 0 || src_w == 0 || src_h == 0 {
        return None;
    }
    let side = src_w.min(src_h);
    let crop_x = (src_w - side) / 2;
    let crop_y = (src_h - side) / 2;
    let edge_usize = edge as usize;
    let out_len = edge_usize.checked_mul(edge_usize)?.checked_mul(4)?;
    let mut out = vec![0u8; out_len];
    let stride = src_w as usize;

    for dy in 0..edge {
        let y0 = crop_y + ((u64::from(dy) * u64::from(side)) / u64::from(edge)) as u32;
        let y1 = crop_y + (((u64::from(dy + 1) * u64::from(side) + u64::from(edge) - 1) / u64::from(edge)) as u32).min(side);
        let y1 = y1
            .max(y0.saturating_add(1))
            .min(crop_y.saturating_add(side));
        for dx in 0..edge {
            let x0 = crop_x + ((u64::from(dx) * u64::from(side)) / u64::from(edge)) as u32;
            let x1 = crop_x + (((u64::from(dx + 1) * u64::from(side) + u64::from(edge) - 1) / u64::from(edge)) as u32).min(side);
            let x1 = x1
                .max(x0.saturating_add(1))
                .min(crop_x.saturating_add(side));

            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let index = (sy as usize)
                        .saturating_mul(stride)
                        .saturating_add(sx as usize)
                        .saturating_mul(4);
                    if let Some(pixel) = src.get(index..index.saturating_add(4)) {
                        sum[0] = sum[0].saturating_add(u32::from(pixel[0]));
                        sum[1] = sum[1].saturating_add(u32::from(pixel[1]));
                        sum[2] = sum[2].saturating_add(u32::from(pixel[2]));
                        sum[3] = sum[3].saturating_add(u32::from(pixel[3]));
                        count = count.saturating_add(1);
                    }
                }
            }
            if count == 0 {
                continue;
            }
            let dst_index = ((dy as usize) * edge_usize + dx as usize) * 4;
            if let Some(dst) = out.get_mut(dst_index..dst_index.saturating_add(4)) {
                dst[0] = ((sum[0] + count / 2) / count) as u8;
                dst[1] = ((sum[1] + count / 2) / count) as u8;
                dst[2] = ((sum[2] + count / 2) / count) as u8;
                dst[3] = ((sum[3] + count / 2) / count) as u8;
            }
        }
    }

    apply_rounded_corner_mask(&mut out, edge);
    Some(AlbumArtThumbnail {
        edge,
        pixels: Arc::from(out),
    })
}

fn apply_rounded_corner_mask(pixels: &mut [u8], edge: u32) {
    if edge < 4 {
        return;
    }
    let edge_f = edge as f32;
    let half = edge_f / 2.0;
    let radius = (edge_f * 0.13).clamp(2.0, 24.0);
    let inner = (half - radius).max(0.0);
    for y in 0..edge {
        for x in 0..edge {
            let px = (x as f32 + 0.5 - half).abs() - inner;
            let py = (y as f32 + 0.5 - half).abs() - inner;
            let outside = q_sqrt(px.max(0.0) * px.max(0.0) + py.max(0.0) * py.max(0.0));
            let inside = px.max(py).min(0.0);
            let signed_distance = outside + inside - radius;
            let coverage = (0.5 - signed_distance).clamp(0.0, 1.0);
            if coverage >= 1.0 {
                continue;
            }
            let index = ((y as usize) * edge as usize + x as usize) * 4 + 3;
            if let Some(alpha) = pixels.get_mut(index) {
                let masked = (f32::from(*alpha) * coverage).round().clamp(0.0, 255.0) as u8;
                *alpha = masked;
            }
        }
    }
}

fn q_sqrt(value: f32) -> f32 {
    if value <= 0.0 { 0.0 } else { value.sqrt() }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn artwork_snapshot(bytes: &[u8]) -> AlbumArtSnapshot {
        let store = catplay_carplay::album_art::AlbumArtStore::new();
        let generation = store.begin_track(Some(7));
        store
            .accept_artwork(7, generation, bytes)
            .expect("synthetic artwork satisfies store validation")
    }

    /// Tiny synthetic baseline grayscale JPEG (8x8, mid-gray) generated in
    /// memory. It is valid input for `catplay_jpeg` and has no real content.
    pub(crate) fn synthetic_jpeg_gray() -> Vec<u8> {
        synthetic_jpeg_with_sof(0xC0, &[1, 1, 0x11, 0])
    }

    /// Synthetic progressive (SOF2) JPEG header for the unsupported-sampling
    /// fallback regression test. The decoder rejects it at the header check.
    pub(crate) fn synthetic_jpeg_progressive() -> Vec<u8> {
        synthetic_jpeg_with_sof(0xC2, &[1, 1, 0x11, 0])
    }

    /// Synthetic baseline 4:2:2 (Y h=2 v=1) JPEG header for the unsupported
    /// subsampling fallback regression test.
    pub(crate) fn synthetic_jpeg_yuv422() -> Vec<u8> {
        synthetic_jpeg_with_sof(0xC0, &[3, 1, 0x21, 0, 2, 0x11, 0, 3, 0x11, 0])
    }

    fn synthetic_jpeg_with_sof(marker: u8, components: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, 0xD8]);
        let mut dqt = vec![0u8];
        dqt.extend_from_slice(&[1u8; 64]);
        push_jpeg_segment(&mut out, 0xDB, &dqt);
        let mut sof = vec![8u8, 0, 8, 0, 8];
        let count = components.first().copied().unwrap_or(0);
        sof.push(count);
        sof.extend_from_slice(components.get(1..).unwrap_or(&[]));
        push_jpeg_segment(&mut out, marker, &sof);
        let mut dht_dc = vec![0x00u8];
        dht_dc.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        dht_dc.push(0);
        push_jpeg_segment(&mut out, 0xC4, &dht_dc);
        let mut dht_ac = vec![0x10u8];
        dht_ac.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        dht_ac.push(0);
        push_jpeg_segment(&mut out, 0xC4, &dht_ac);
        let sos = [1u8, 1, 0x00, 0, 63, 0];
        push_jpeg_segment(&mut out, 0xDA, &sos);
        // One DC category-0 symbol (bit 0), one AC EOB symbol (bit 0), padded with 1s.
        out.push(0x3F);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn push_jpeg_segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
        out.push(0xFF);
        out.push(marker);
        let len = (payload.len() + 2) as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
    }

    /// Colorful synthetic RGBA PNG generated in memory (no filesystem input).
    pub(crate) fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
        synthetic_png_seeded(width, height, 0)
    }

    pub(crate) fn synthetic_png_seeded(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let width = width.max(1);
        let height = height.max(1);
        let mut raw = Vec::new();
        for y in 0..height {
            raw.push(0); // filter: None
            for x in 0..width {
                let r = (24 + (x * 200) / width + u32::from(seed)).min(255) as u8;
                let g = (32 + (y * 176) / height).min(255) as u8;
                let b = if ((x + y) / 6) % 2 == 0 { 214 } else { 74 };
                raw.extend_from_slice(&[r, g, b, 255]);
            }
        }
        let mut png = Vec::new();
        png.extend_from_slice(&PNG_MAGIC);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_png_chunk(&mut png, b"IHDR", &ihdr);
        let mut zlib = vec![0x78, 0x01];
        let mut offset = 0usize;
        while offset < raw.len() {
            let chunk_len = (raw.len() - offset).min(65_535);
            let final_block = offset + chunk_len == raw.len();
            zlib.push(u8::from(final_block));
            let len_u16 = chunk_len as u16;
            zlib.extend_from_slice(&len_u16.to_le_bytes());
            zlib.extend_from_slice(&(!len_u16).to_le_bytes());
            if let Some(chunk) = raw.get(offset..offset + chunk_len) {
                zlib.extend_from_slice(chunk);
            }
            offset += chunk_len;
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
        push_png_chunk(&mut png, b"IDAT", &zlib);
        push_png_chunk(&mut png, b"IEND", &[]);
        png
    }

    fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(out.get(start..).unwrap_or(&[]));
        out.extend_from_slice(&crc.to_be_bytes());
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    fn adler32(data: &[u8]) -> u32 {
        let mut a = 1u32;
        let mut b = 0u32;
        for &byte in data {
            a = (a + u32::from(byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        (b << 16) | a
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn decodes_synthetic_png_and_jpeg_into_rounded_thumbnails() {
        let png = artwork_snapshot(&synthetic_png(64, 32));
        let mut cache = AlbumArtCache::new();
        let thumb = cache.thumbnail(&png).expect("synthetic PNG decodes");
        assert_eq!(thumb.edge(), ALBUM_ART_THUMBNAIL_EDGE);
        assert_eq!(
            thumb.rgba().len(),
            (ALBUM_ART_THUMBNAIL_EDGE * ALBUM_ART_THUMBNAIL_EDGE * 4) as usize
        );
        let alpha = |x: u32, y: u32| {
            let i = ((y * thumb.edge() + x) * 4 + 3) as usize;
            thumb.rgba()[i]
        };
        assert_eq!(alpha(0, 0), 0, "rounded corner must be transparent");
        assert_eq!(alpha(thumb.edge() - 1, 0), 0);
        assert_eq!(alpha(0, thumb.edge() - 1), 0);
        assert_eq!(alpha(thumb.edge() / 2, thumb.edge() / 2), 255);
        // Aspect fill: the center of the wide synthetic gradient stays colorful.
        let center = ((thumb.edge() / 2 * thumb.edge() + thumb.edge() / 2) * 4) as usize;
        assert_ne!(&thumb.rgba()[center..center + 3], &[0, 0, 0]);
        assert!(thumb.rgba()[center] > 24);
        assert!(thumb.rgba()[center + 1] > 32);

        let jpeg = artwork_snapshot(&synthetic_jpeg_gray());
        let thumb = cache.thumbnail(&jpeg).expect("synthetic JPEG decodes");
        assert_eq!(thumb.edge(), ALBUM_ART_THUMBNAIL_EDGE);
        let center = ((thumb.edge() / 2 * thumb.edge() + thumb.edge() / 2) * 4) as usize;
        let gray = &thumb.rgba()[center..center + 4];
        assert_eq!(gray[0], gray[1]);
        assert_eq!(gray[1], gray[2]);
        assert!(gray[0].abs_diff(128) <= 2, "expected mid-gray, got {gray:?}");
        assert_eq!(gray[3], 255);
    }

    #[test]
    fn caches_unchanged_art_and_decodes_new_bytes_once() {
        let store = catplay_carplay::album_art::AlbumArtStore::new();
        let generation = store.begin_track(Some(3));
        let bytes = synthetic_png(24, 24);
        let first = store.accept_artwork(3, generation, &bytes).unwrap();
        let mut cache = AlbumArtCache::new();
        let thumb_a = cache.thumbnail(&first).expect("valid PNG");
        let thumb_b = cache.thumbnail(&first.clone()).expect("valid PNG clone");
        assert_eq!(cache.decode_count(), 1);
        assert!(Arc::ptr_eq(&thumb_a, &thumb_b), "same snapshot must hit cache");

        // Same key fields but different valid bytes: byte equality must miss and decode.
        let changed = synthetic_png_seeded(24, 24, 37);
        assert_eq!(changed.len(), bytes.len());
        let second = store.accept_artwork(3, generation, &changed).unwrap();
        assert_eq!(second.generation(), first.generation());
        assert_eq!(second.transfer_id(), first.transfer_id());
        assert_eq!(second.mime(), first.mime());
        assert_eq!(second.bytes().len(), first.bytes().len());
        let thumb_c = cache.thumbnail(&second).expect("changed PNG");
        assert_eq!(cache.decode_count(), 2);
        assert!(!Arc::ptr_eq(&thumb_a, &thumb_c));

        // A new track generation with identical bytes uses a new key.
        let next_generation = store.begin_track(Some(3));
        let third = store.accept_artwork(3, next_generation, &bytes).unwrap();
        let _ = cache.thumbnail(&third).expect("new generation PNG");
        assert_eq!(cache.decode_count(), 3);
    }

    #[test]
    fn corrupt_truncated_oversized_and_unsupported_art_fall_back_quietly() {
        let mut cache = AlbumArtCache::new();
        let corrupt_png = artwork_snapshot(&{
            let mut bytes = PNG_MAGIC.to_vec();
            bytes.extend_from_slice(b"SECRET_CORRUPT_ART_BYTES");
            bytes
        });
        let first = cache.thumbnail(&corrupt_png);
        assert!(first.is_none());
        assert!(cache.thumbnail(&corrupt_png).is_none());
        assert_eq!(cache.decode_count(), 1, "failed decode must be cached");

        let corrupt_jpeg = artwork_snapshot(&{
            let mut bytes = JPEG_MAGIC.to_vec();
            bytes.extend_from_slice(b"SECRET_TRUNCATED_JPEG");
            bytes
        });
        assert!(cache.thumbnail(&corrupt_jpeg).is_none());
        assert_eq!(cache.decode_count(), 2);

        // Header claims dimensions beyond the 1024x1024 guard.
        let mut oversized = PNG_MAGIC.to_vec();
        oversized.extend_from_slice(&[0, 0, 0, 13]);
        oversized.extend_from_slice(b"IHDR");
        oversized.extend_from_slice(&1025u32.to_be_bytes());
        oversized.extend_from_slice(&1u32.to_be_bytes());
        oversized.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let oversized_snapshot = artwork_snapshot(&oversized);
        assert!(cache.thumbnail(&oversized_snapshot).is_none());

        // Header is a PNG but bytes/header are otherwise okay; decoder rejects.
        let truncated = artwork_snapshot(&{
            let png = synthetic_png(16, 16);
            png.get(..png.len() / 2).unwrap_or(&png).to_vec()
        });
        assert!(cache.thumbnail(&truncated).is_none());

        // Direct helper rejects empty, wrong-magic and unsupported MIME snapshots.
        assert!(decode_thumbnail(&artwork_snapshot(&synthetic_jpeg_gray())).is_ok());
        assert!(jpeg_dimensions(b"").is_none());
        assert!(png_dimensions(b"not a png").is_none());
        assert!(jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00]).is_none());
        assert!(png_dimensions(&[0x89, 0x50, 0x4E, 0x47]).is_none());
        assert_eq!(validate_dimensions(1024, 1024), Ok(()));
        assert_eq!(validate_dimensions(1025, 1), Err(DecodeError::DimensionLimit));
        assert_eq!(validate_dimensions(1, 1025), Err(DecodeError::DimensionLimit));
        assert_eq!(validate_dimensions(0, 1), Err(DecodeError::InvalidHeader));
        assert_eq!(build_thumbnail(&[], 0, 0, ALBUM_ART_THUMBNAIL_EDGE), None);
    }

    #[test]
    fn progressive_and_422_jpeg_are_rejected_calmly_with_cached_fallback() {
        let mut cache = WidgetAlbumArtCache::new();
        for bytes in [synthetic_jpeg_progressive(), synthetic_jpeg_yuv422()] {
            let snapshot = artwork_snapshot(&bytes);
            assert_eq!(decode_thumbnail(&snapshot), Err(DecodeError::UnsupportedJpegSubsampling));
            assert!(cache.thumbnail(&snapshot).is_none());
            // Failed decode remains cached: unchanged artwork is not retried.
            assert!(cache.thumbnail(&snapshot).is_none());
        }
        assert_eq!(cache.decode_count(), 2);
    }

    #[test]
    fn decode_caps_are_bounded_for_64_mib_devices() {
        assert_eq!(MAX_ALBUM_ART_SOURCE_DIMENSION, 1024);
        assert_eq!(MAX_ALBUM_ART_SOURCE_PIXELS, 1_048_576);
        assert_eq!(MAX_ALBUM_ART_DECODE_BYTES, 4 * 1024 * 1024);
        assert_eq!(validate_dimensions(1024, 1024), Ok(()));
    }

    #[test]
    fn debug_does_not_expose_pixels_or_artwork_bytes() {
        let snapshot = artwork_snapshot(&synthetic_png(12, 12));
        let thumbnail = AlbumArtCache::new()
            .thumbnail(&snapshot)
            .expect("valid png");
        let debug = format!("{thumbnail:?}");
        assert!(debug.contains("edge"));
        assert!(!debug.contains("SECRET"));
        let cache_debug = format!("{:?}", AlbumArtCache::new());
        assert!(cache_debug.contains("decode_count"));
    }
}
