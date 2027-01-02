//! Bounded, allocation-owning NV12 video codec seam.
//!
//! This module defines the owned frame type and the decoder/encoder traits
//! used by the live split-screen and dual-stream (`AltScreen`) composition
//! paths. The owned [`Nv12Surface`] can be handed directly to
//! [`crate::nv12_composition`] through [`Nv12Surface::data`] and
//! [`Nv12Surface::layout`] (or [`Nv12Surface::as_composition_surface`]), so
//! composition requires no copies or codec-specific types.
//!
//! The traits intentionally stay synchronous and object-safe. Hardware and
//! software backends plug in behind them without changing the composition
//! pipeline. No backend, device access or passthrough proxy behavior lives
//! here.

use crate::nv12_composition::{Nv12Layout, Nv12Surface as BorrowedNv12Surface};

/// Errors reported by video decoder and encoder backends.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("unsupported video format")]
    UnsupportedFormat,
    #[error("invalid video dimensions")]
    InvalidDimensions,
    #[error("invalid video buffer")]
    InvalidBuffer,
    #[error("decoder requires a keyframe")]
    NeedsKeyframe,
    #[error("video codec backend error: {0}")]
    Backend(String),
}

/// An owned, even-dimension linear NV12 image with validated plane bounds.
///
/// Luma starts at offset 0 and is followed immediately by the interleaved UV
/// plane. `y_stride` and `uv_stride` are independent, so padded rows are
/// supported. [`Self::layout`] maps the surface onto the allocation-free
/// [`crate::nv12_composition`] layout with `uv_offset = y_stride * height`.
///
/// The total backing length is `y_stride * height + uv_stride * (height / 2)`
/// and must not exceed `isize::MAX`. Extra trailing bytes supplied through
/// [`Self::from_vec`] are discarded, so [`Self::data`] and equality always
/// cover exactly the two active planes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nv12Surface {
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    y_len: usize,
    uv_len: usize,
    data: Vec<u8>,
}

/// Frame terminology alias for [`Nv12Surface`].
pub type Nv12Frame = Nv12Surface;

impl Nv12Surface {
    /// Creates a zero-initialized NV12 surface.
    ///
    /// Dimensions must be non-zero and even. Strides must be at least `width`,
    /// `uv_stride` must be even, the backing plane sizes must not overflow,
    /// and the total length must not exceed `isize::MAX`.
    pub fn new(width: usize, height: usize, y_stride: usize, uv_stride: usize) -> Result<Self, CodecError> {
        let (y_len, uv_len) = validate_geometry(width, height, y_stride, uv_stride)?;
        let total = y_len
            .checked_add(uv_len)
            .ok_or(CodecError::InvalidDimensions)?;
        Ok(Self {
            width,
            height,
            y_stride,
            uv_stride,
            y_len,
            uv_len,
            data: vec![0; total],
        })
    }

    /// Creates a surface from separate borrowed luma and interleaved UV planes.
    ///
    /// Each plane must contain at least its full strided height. Extra padding
    /// or trailing bytes in the source slices are ignored.
    pub fn from_planes(width: usize, height: usize, y_stride: usize, uv_stride: usize, y: &[u8], uv: &[u8]) -> Result<Self, CodecError> {
        let (y_len, uv_len) = validate_geometry(width, height, y_stride, uv_stride)?;
        let total = y_len
            .checked_add(uv_len)
            .ok_or(CodecError::InvalidDimensions)?;
        if y.len() < y_len || uv.len() < uv_len {
            return Err(CodecError::InvalidBuffer);
        }
        let mut data = Vec::with_capacity(total);
        data.extend_from_slice(&y[..y_len]);
        data.extend_from_slice(&uv[..uv_len]);
        Ok(Self {
            width,
            height,
            y_stride,
            uv_stride,
            y_len,
            uv_len,
            data,
        })
    }

    /// Wraps an owned contiguous buffer containing luma followed by interleaved UV.
    ///
    /// The buffer must be at least `y_stride * height + uv_stride * (height / 2)`
    /// bytes long. Any extra trailing bytes are discarded so [`Self::data`] and
    /// equality cover exactly the two active planes.
    pub fn from_vec(width: usize, height: usize, y_stride: usize, uv_stride: usize, mut data: Vec<u8>) -> Result<Self, CodecError> {
        let (y_len, uv_len) = validate_geometry(width, height, y_stride, uv_stride)?;
        let total = y_len
            .checked_add(uv_len)
            .ok_or(CodecError::InvalidDimensions)?;
        if data.len() < total {
            return Err(CodecError::InvalidBuffer);
        }
        data.truncate(total);
        Ok(Self {
            width,
            height,
            y_stride,
            uv_stride,
            y_len,
            uv_len,
            data,
        })
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    pub const fn y_stride(&self) -> usize {
        self.y_stride
    }

    pub const fn uv_stride(&self) -> usize {
        self.uv_stride
    }

    /// Length in bytes of the strided luma plane (`y_stride * height`).
    pub const fn y_len(&self) -> usize {
        self.y_len
    }

    /// Length in bytes of the strided interleaved UV plane (`uv_stride * height / 2`).
    pub const fn uv_len(&self) -> usize {
        self.uv_len
    }

    /// Full strided luma plane, including row padding.
    pub fn y(&self) -> &[u8] {
        &self.data[..self.y_len]
    }

    /// Full strided interleaved UV plane, including row padding.
    pub fn uv(&self) -> &[u8] {
        &self.data[self.y_len..self.y_len + self.uv_len]
    }

    /// Mutable strided luma plane, including row padding.
    pub fn y_mut(&mut self) -> &mut [u8] {
        let (y, _) = self.data.split_at_mut(self.y_len);
        y
    }

    /// Mutable strided interleaved UV plane, including row padding.
    pub fn uv_mut(&mut self) -> &mut [u8] {
        let (_, uv) = self.data.split_at_mut(self.y_len);
        &mut uv[..self.uv_len]
    }

    /// Full contiguous backing buffer (luma followed by UV).
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Mutable full contiguous backing buffer.
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Layout for [`crate::nv12_composition`] with packed `uv_offset`.
    pub const fn layout(&self) -> Nv12Layout {
        Nv12Layout {
            width: self.width,
            height: self.height,
            y_stride: self.y_stride,
            uv_stride: self.uv_stride,
            uv_offset: self.y_len,
        }
    }

    /// Borrows this surface as the [`crate::nv12_composition`] surface type.
    pub const fn as_composition_surface(&self) -> BorrowedNv12Surface<'_> {
        BorrowedNv12Surface {
            data: self.data.as_slice(),
            layout: self.layout(),
        }
    }
}

fn validate_geometry(width: usize, height: usize, y_stride: usize, uv_stride: usize) -> Result<(usize, usize), CodecError> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(CodecError::InvalidDimensions);
    }
    if y_stride < width || uv_stride < width || uv_stride % 2 != 0 {
        return Err(CodecError::InvalidDimensions);
    }
    let y_len = y_stride
        .checked_mul(height)
        .ok_or(CodecError::InvalidDimensions)?;
    let uv_len = uv_stride
        .checked_mul(height / 2)
        .ok_or(CodecError::InvalidDimensions)?;
    let total = y_len
        .checked_add(uv_len)
        .ok_or(CodecError::InvalidDimensions)?;
    if total > isize::MAX as usize {
        return Err(CodecError::InvalidDimensions);
    }
    Ok((y_len, uv_len))
}

/// A single encoded Annex-B access unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedFrame {
    pub bytes: Vec<u8>,
    pub is_keyframe: bool,
}

impl EncodedFrame {
    pub fn new(bytes: Vec<u8>, is_keyframe: bool) -> Self {
        Self { bytes, is_keyframe }
    }
}

/// Synchronous decoder for one configured H.264 stream.
///
/// `decode` consumes one Annex-B access unit and returns an owned NV12 frame,
/// or `Ok(None)` when the input carries no displayable picture (for example
/// configuration-only data). A delta access unit received before the first
/// keyframe returns [`CodecError::NeedsKeyframe`].
///
/// `reset` discards all stream state, including keyframe state and any
/// buffered pictures; the next usable input must be a keyframe.
pub trait VideoDecoder {
    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<Nv12Surface>, CodecError>;

    fn reset(&mut self);
}

/// Synchronous encoder for one configured stream.
///
/// `encode` produces one encoded access unit for `surface`. When `force_idr` is
/// true the encoder must emit an IDR/keyframe access unit regardless of its
/// current GOP position.
///
/// `reset` discards all encoder stream state (reference frames, GOP position
/// and pending output); the next encoded access unit is independent of the
/// previous stream.
pub trait VideoEncoder {
    fn encode(&mut self, surface: &Nv12Surface, force_idr: bool) -> Result<EncodedFrame, CodecError>;

    fn reset(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nv12_composition::{Nv12Blit, Nv12Rect, compose_nv12};

    const MOCK_HEADER_LEN: usize = 1 + 4 * 4;

    fn mock_packet(surface: &Nv12Surface, is_keyframe: bool) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MOCK_HEADER_LEN + surface.data().len());
        bytes.push(u8::from(is_keyframe));
        bytes.extend_from_slice(&(surface.width() as u32).to_le_bytes());
        bytes.extend_from_slice(&(surface.height() as u32).to_le_bytes());
        bytes.extend_from_slice(&(surface.y_stride() as u32).to_le_bytes());
        bytes.extend_from_slice(&(surface.uv_stride() as u32).to_le_bytes());
        bytes.extend_from_slice(surface.data());
        bytes
    }

    fn parse_mock_packet(packet: &[u8]) -> Result<(bool, Nv12Surface), CodecError> {
        if packet.len() < MOCK_HEADER_LEN {
            return Err(CodecError::InvalidBuffer);
        }
        let flag = packet[0];
        if flag > 1 {
            return Err(CodecError::UnsupportedFormat);
        }
        let field = |offset: usize| -> usize {
            let raw: [u8; 4] = packet[offset..offset + 4].try_into().expect("4-byte field");
            u32::from_le_bytes(raw) as usize
        };
        let width = field(1);
        let height = field(5);
        let y_stride = field(9);
        let uv_stride = field(13);
        let payload = &packet[MOCK_HEADER_LEN..];
        let surface = Nv12Surface::from_vec(width, height, y_stride, uv_stride, payload.to_vec())?;
        Ok((flag == 1, surface))
    }

    struct MockDecoder {
        saw_keyframe: bool,
        decoded: usize,
    }

    impl MockDecoder {
        fn new() -> Self {
            Self {
                saw_keyframe: false,
                decoded: 0,
            }
        }
    }

    impl VideoDecoder for MockDecoder {
        fn decode(&mut self, annex_b: &[u8]) -> Result<Option<Nv12Surface>, CodecError> {
            if annex_b.is_empty() {
                return Ok(None);
            }
            let (is_keyframe, surface) = parse_mock_packet(annex_b)?;
            if !is_keyframe && !self.saw_keyframe {
                return Err(CodecError::NeedsKeyframe);
            }
            if is_keyframe {
                self.saw_keyframe = true;
            }
            self.decoded += 1;
            Ok(Some(surface))
        }

        fn reset(&mut self) {
            self.saw_keyframe = false;
            self.decoded = 0;
        }
    }

    struct MockEncoder {
        encoded: usize,
        forced_idrs: usize,
    }

    impl MockEncoder {
        fn new() -> Self {
            Self {
                encoded: 0,
                forced_idrs: 0,
            }
        }
    }

    impl VideoEncoder for MockEncoder {
        fn encode(&mut self, surface: &Nv12Surface, force_idr: bool) -> Result<EncodedFrame, CodecError> {
            let is_keyframe = force_idr || self.encoded == 0;
            self.encoded += 1;
            if force_idr {
                self.forced_idrs += 1;
            }
            Ok(EncodedFrame {
                bytes: mock_packet(surface, is_keyframe),
                is_keyframe,
            })
        }

        fn reset(&mut self) {
            self.encoded = 0;
            self.forced_idrs = 0;
        }
    }

    #[test]
    fn rejects_invalid_dimensions_and_strides() {
        let invalid = [
            (0, 2, 2, 2),
            (2, 0, 2, 2),
            (3, 2, 4, 4),
            (2, 3, 2, 2),
            (1, 2, 2, 2),
            (2, 1, 2, 2),
            (4, 4, 2, 4),
            (4, 4, 4, 2),
            (4, 4, 4, 5),
            (4, 4, 4, 3),
            (4, 4, usize::MAX, 4),
            (4, 4, 4, usize::MAX),
            (4, 4, usize::MAX / 2, 4),
            // Total length fits usize but exceeds isize::MAX.
            (2, 2, (isize::MAX as usize / 2) + 1, 2),
        ];
        for (width, height, y_stride, uv_stride) in invalid {
            assert_eq!(
                Nv12Surface::new(width, height, y_stride, uv_stride).unwrap_err(),
                CodecError::InvalidDimensions,
                "dimensions {width}x{height}, strides {y_stride}/{uv_stride}"
            );
        }
        let (width, height, y_stride, uv_stride) = (2, 2, (isize::MAX as usize / 2) + 1, 2);
        assert_eq!(
            Nv12Surface::from_vec(width, height, y_stride, uv_stride, Vec::new()).unwrap_err(),
            CodecError::InvalidDimensions
        );
        assert_eq!(
            Nv12Surface::from_planes(width, height, y_stride, uv_stride, &[], &[]).unwrap_err(),
            CodecError::InvalidDimensions
        );
    }

    #[test]
    fn validates_plane_bounds() {
        let y = vec![0x11; 24];
        let uv = vec![0x22; 12];

        assert_eq!(
            Nv12Surface::from_planes(4, 4, 6, 6, &y[..23], &uv).unwrap_err(),
            CodecError::InvalidBuffer
        );
        assert_eq!(
            Nv12Surface::from_planes(4, 4, 6, 6, &y, &uv[..11]).unwrap_err(),
            CodecError::InvalidBuffer
        );
        assert_eq!(
            Nv12Surface::from_vec(4, 4, 6, 6, vec![0; 35]).unwrap_err(),
            CodecError::InvalidBuffer
        );

        let mut surface = Nv12Surface::from_planes(4, 4, 6, 6, &y, &uv).unwrap();
        assert_eq!(surface.y().len(), 24);
        assert_eq!(surface.uv().len(), 12);
        assert_eq!(surface.data().len(), 36);
        assert!(surface.y().iter().all(|&b| b == 0x11));
        assert!(surface.uv().iter().all(|&b| b == 0x22));

        surface.y_mut()[3] = 0xaa;
        surface.uv_mut()[1] = 0xbb;
        assert_eq!(surface.y()[3], 0xaa);
        assert_eq!(surface.uv()[1], 0xbb);

        // Extra trailing bytes from_vec are trimmed to the two active planes.
        let mut padded = vec![0x33; 36];
        padded.extend_from_slice(&[0x99; 4]);
        let larger = Nv12Surface::from_vec(4, 4, 6, 6, padded).unwrap();
        let exact = Nv12Surface::from_planes(4, 4, 6, 6, &[0x33; 36], &[0x33; 12]).unwrap();
        assert_eq!(larger.data().len(), 36);
        assert_eq!(larger.y(), &[0x33; 24]);
        assert_eq!(larger.uv(), &[0x33; 12]);
        assert_eq!(larger, exact);

        // Extra trailing bytes in from_planes are ignored and copied planes are exact.
        let mut padded_y = y.clone();
        padded_y.extend_from_slice(&[0x44; 8]);
        let mut padded_uv = uv.clone();
        padded_uv.extend_from_slice(&[0x55; 8]);
        let exact = Nv12Surface::from_planes(4, 4, 6, 6, &padded_y, &padded_uv).unwrap();
        assert_eq!(exact.data().len(), 36);
        assert_eq!(exact.y(), &y[..]);
        assert_eq!(exact.uv(), &uv[..]);
    }

    #[test]
    fn layout_matches_nv12_composition() {
        let surface = Nv12Surface::new(4, 2, 6, 8).unwrap();
        let layout = surface.layout();
        assert_eq!(
            layout,
            Nv12Layout {
                width: 4,
                height: 2,
                y_stride: 6,
                uv_stride: 8,
                uv_offset: 12,
            }
        );
        assert_eq!(surface.y_len(), 12);
        assert_eq!(surface.uv_len(), 8);

        let borrowed = surface.as_composition_surface();
        assert_eq!(borrowed.data, surface.data());
        assert_eq!(borrowed.layout, layout);
    }

    #[test]
    fn mock_decode_compose_encode_round_trip() {
        fn patterned(width: usize, height: usize, y_stride: usize, uv_stride: usize, seed: u8) -> Nv12Surface {
            let mut surface = Nv12Surface::new(width, height, y_stride, uv_stride).unwrap();
            for (index, byte) in surface.data_mut().iter_mut().enumerate() {
                *byte = seed.wrapping_add(index as u8);
            }
            surface
        }

        let left = patterned(4, 4, 6, 6, 0x10);
        let right = patterned(4, 4, 6, 6, 0x80);

        let mut dest = Nv12Surface::new(8, 4, 10, 10).unwrap();
        dest.data_mut().fill(0xee);

        let rect = Nv12Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let dest_layout = dest.layout();
        compose_nv12(
            dest.data_mut(),
            dest_layout,
            &[
                Nv12Blit {
                    source: left.data(),
                    layout: left.layout(),
                    source_rect: rect,
                    dest_x: 0,
                    dest_y: 0,
                },
                Nv12Blit {
                    source: right.data(),
                    layout: right.layout(),
                    source_rect: rect,
                    dest_x: 4,
                    dest_y: 0,
                },
            ],
        )
        .unwrap();

        for row in 0..4 {
            let dst_y = row * 10;
            let left_y = row * 6;
            let right_y = row * 6;
            assert_eq!(&dest.y()[dst_y..dst_y + 4], &left.y()[left_y..left_y + 4]);
            assert_eq!(&dest.y()[dst_y + 4..dst_y + 8], &right.y()[right_y..right_y + 4]);
            assert_eq!(&dest.y()[dst_y + 8..dst_y + 10], &[0xee; 2]);
        }
        for row in 0..2 {
            let dst_uv = row * 10;
            let src_uv = row * 6;
            assert_eq!(&dest.uv()[dst_uv..dst_uv + 4], &left.uv()[src_uv..src_uv + 4]);
            assert_eq!(&dest.uv()[dst_uv + 4..dst_uv + 8], &right.uv()[src_uv..src_uv + 4]);
            assert_eq!(&dest.uv()[dst_uv + 8..dst_uv + 10], &[0xee; 2]);
        }

        // Decode an input frame, compose it into the split destination, then
        // encode the composed frame and decode it again.
        let mut decoder = MockDecoder::new();
        let mut encoder = MockEncoder::new();

        let left_packet = mock_packet(&left, true);
        let decoded_left = decoder.decode(&left_packet).unwrap().expect("keyframe");
        assert_eq!(decoded_left, left);
        assert_eq!(decoder.decoded, 1);

        // Empty input produces no picture.
        assert_eq!(decoder.decode(&[]).unwrap(), None);

        let encoded = encoder.encode(&dest, false).unwrap();
        assert!(encoded.is_keyframe, "first frame of a stream is a keyframe");

        let decoded_dest = decoder
            .decode(&encoded.bytes)
            .unwrap()
            .expect("composed frame");
        assert_eq!(decoded_dest, dest);
        assert_eq!(decoded_dest.layout(), dest.layout());
        assert_eq!(decoder.decoded, 2);
        assert_eq!(encoder.encoded, 1);
    }

    #[test]
    fn force_idr_produces_keyframe_and_marks_bitstream() {
        let surface = Nv12Surface::new(2, 2, 2, 2).unwrap();
        let mut encoder = MockEncoder::new();

        let first = encoder.encode(&surface, false).unwrap();
        assert!(first.is_keyframe);
        assert_eq!(parse_mock_packet(&first.bytes).unwrap().0, true);

        let delta = encoder.encode(&surface, false).unwrap();
        assert!(!delta.is_keyframe);
        assert_eq!(parse_mock_packet(&delta.bytes).unwrap().0, false);

        let forced = encoder.encode(&surface, true).unwrap();
        assert!(forced.is_keyframe);
        assert_eq!(parse_mock_packet(&forced.bytes).unwrap().0, true);
        assert_eq!(encoder.encoded, 3);
        assert_eq!(encoder.forced_idrs, 1);

        // A forced IDR is also required mid-stream after a delta.
        let forced_again = encoder.encode(&surface, true).unwrap();
        assert!(forced_again.is_keyframe);
        assert_eq!(encoder.forced_idrs, 2);
    }

    #[test]
    fn reset_clears_decoder_and_encoder_state() {
        let surface = Nv12Surface::new(4, 4, 4, 4).unwrap();
        let keyframe = mock_packet(&surface, true);
        let delta = mock_packet(&surface, false);

        let mut decoder = MockDecoder::new();
        assert_eq!(decoder.decode(&delta), Err(CodecError::NeedsKeyframe));
        assert!(decoder.decode(&keyframe).unwrap().is_some());
        assert!(decoder.decode(&delta).unwrap().is_some());
        assert_eq!(decoder.decoded, 2);

        decoder.reset();
        assert_eq!(decoder.decoded, 0);
        assert_eq!(decoder.decode(&delta), Err(CodecError::NeedsKeyframe));
        assert_eq!(decoder.decoded, 0);
        assert!(decoder.decode(&keyframe).unwrap().is_some());
        assert_eq!(decoder.decoded, 1);

        let mut encoder = MockEncoder::new();
        assert!(encoder.encode(&surface, false).unwrap().is_keyframe);
        assert!(!encoder.encode(&surface, false).unwrap().is_keyframe);
        assert_eq!(encoder.encoded, 2);

        encoder.reset();
        assert_eq!(encoder.encoded, 0);
        assert_eq!(encoder.forced_idrs, 0);
        // After reset the encoder starts a fresh stream with a keyframe.
        assert!(encoder.encode(&surface, false).unwrap().is_keyframe);
        assert_eq!(encoder.encoded, 1);
    }

    #[test]
    fn decoder_and_encoder_are_object_safe() {
        let surface = Nv12Surface::new(4, 2, 4, 4).unwrap();
        let mut decoder: Box<dyn VideoDecoder> = Box::new(MockDecoder::new());
        let mut encoder: Box<dyn VideoEncoder> = Box::new(MockEncoder::new());

        let keyframe = encoder.encode(&surface, false).unwrap();
        assert!(keyframe.is_keyframe);
        assert_eq!(decoder.decode(&keyframe.bytes).unwrap(), Some(surface.clone()));

        let delta = encoder.encode(&surface, false).unwrap();
        assert!(!delta.is_keyframe);
        decoder.reset();
        assert_eq!(decoder.decode(&delta.bytes), Err(CodecError::NeedsKeyframe));
        assert_eq!(decoder.decode(&keyframe.bytes).unwrap(), Some(surface.clone()));

        encoder.reset();
        assert!(encoder.encode(&surface, false).unwrap().is_keyframe);
    }

    #[test]
    fn rejects_malformed_mock_packets_and_backend_errors() {
        let mut decoder = MockDecoder::new();
        assert_eq!(decoder.decode(&[0, 1, 2]), Err(CodecError::InvalidBuffer));
        let mut bad_format = mock_packet(&Nv12Surface::new(2, 2, 2, 2).unwrap(), true);
        bad_format[0] = 2;
        assert_eq!(decoder.decode(&bad_format), Err(CodecError::UnsupportedFormat));

        let err = CodecError::Backend("decoder unavailable".into());
        assert_eq!(err.to_string(), "video codec backend error: decoder unavailable");
    }
}
