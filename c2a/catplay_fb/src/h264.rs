//! Dashboard H.264 encoder interface and backend selection.
//!
//! The dashboard encodes one independently decodable IDR per rendered frame.
//! [`H264Encoder::update_rgba`] appends that IDR access unit (Annex-B NALs,
//! without SPS/PPS) for a single RGBA frame, and
//! [`H264Encoder::get_headers`] appends the matching SPS/PPS for the same
//! configuration. Selection goes through [`create_dashboard_h264_encoder`],
//! which resolves a requested backend through a CPU fallback chain and
//! reports the backend that was actually constructed, so callers (for
//! example the keyframe cache key) record the effective configuration.
//!
//! This slice is offline only: no hardware encoder backend is compiled here
//! and selection never accesses a device. A future hardware backend would
//! implement this same trait and join the available-backend list; until
//! then, requesting one resolves to the CPU fallback.

use bytes::BytesMut;
use log::warn;

#[cfg(feature = "openh264")]
use crate::OpenH264FrameBuffer;
#[cfg(feature = "x264")]
use crate::X264FrameBuffer;
use crate::YuvShadowBufferError;

pub trait H264Encoder {
    /// Encode one RGBA frame, appending exactly one independent IDR access
    /// unit (Annex-B, SPS/PPS excluded) to `out`.
    fn update_rgba(&mut self, rgba: &[u8], out: &mut BytesMut) -> Result<(), H264FrameBufferError>;
    /// Append the SPS/PPS Annex-B headers matching this encoder's
    /// configuration to `out`.
    fn get_headers(&mut self, out: &mut BytesMut) -> Result<(), H264FrameBufferError>;
}

#[derive(Debug, thiserror::Error)]
pub enum H264FrameBufferError {
    #[error("x264 EncoderEncode: {0:?}")]
    X264EncoderEncode(i32),
    #[error("x264 EncoderHeaders: {0:?}")]
    X264EncoderHeaders(i32),
    #[error("x264 EncoderOpenNull")]
    X264EncoderOpenNull,
    #[error("x264 DefaultPreset: {0:?}")]
    X264DefaultPreset(i32),
    #[error("x264 ApplyProfile: {0:?}")]
    X264ApplyProfile(i32),
    #[error("x264 bitstream rewrite: {0}")]
    X264BitstreamRewrite(&'static str),
    #[error("OpenH264: {0}")]
    #[cfg(feature = "openh264")]
    OpenH264(#[from] openh264::Error),
    #[error("Yuv error: {0}")]
    Yuv(#[from] YuvShadowBufferError),
    #[error("no available H264 encoder backend (requested: {0})")]
    NoAvailableBackend(&'static str),
    #[error("mock H264 encoder: {0}")]
    MockEncoder(&'static str),
}

/// A dashboard encoder backend that can be requested at selection time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum H264EncoderBackend {
    /// The compiled-in preferred CPU backend, updated only when the
    /// preferred backend is unavailable.
    Auto,
    /// x264 CPU encoder (existing fallback).
    X264,
    /// OpenH264 CPU encoder.
    OpenH264,
    /// Reserved selection for a future hardware-backed encoder. No hardware
    /// backend is compiled by this crate and this selection claims no
    /// hardware or production support; it always resolves through the CPU
    /// fallback chain and never accesses a device.
    FutureHardware,
}

impl H264EncoderBackend {
    /// The backend preferred when no specific backend is requested. This
    /// mirrors the historical compile-time `H264_ENCODER_BACKEND` choice.
    pub const fn preferred_backend() -> Self {
        #[cfg(feature = "prefer_openh264")]
        {
            Self::OpenH264
        }
        #[cfg(not(feature = "prefer_openh264"))]
        {
            Self::X264
        }
    }

    /// Stable backend name. The `x264` / `openh264` strings are part of the
    /// keyframe cache key format (`"<name>-carplay-v1:fps=<n>"`) and must
    /// not change.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::X264 => "x264",
            Self::OpenH264 => "openh264",
            Self::FutureHardware => "future-hardware",
        }
    }
}

impl Default for H264EncoderBackend {
    fn default() -> Self {
        Self::preferred_backend()
    }
}

/// Backends compiled into this build, in preference order for the fallback
/// chain (preferred backend first, then the others).
pub fn available_h264_encoder_backends() -> &'static [H264EncoderBackend] {
    const AVAILABLE: &[H264EncoderBackend] = &[
        #[cfg(feature = "x264")]
        H264EncoderBackend::X264,
        #[cfg(feature = "openh264")]
        H264EncoderBackend::OpenH264,
    ];
    AVAILABLE
}

/// Ordered, de-duplicated list of backends to try for `requested`: the
/// requested backend when it is concrete and available, then the preferred
/// CPU backend, then any remaining available backends. `Auto` and
/// `FutureHardware` start from the preferred CPU backend.
pub fn h264_encoder_fallback_chain(requested: H264EncoderBackend, available: &[H264EncoderBackend]) -> Vec<H264EncoderBackend> {
    fn push(chain: &mut Vec<H264EncoderBackend>, available: &[H264EncoderBackend], backend: H264EncoderBackend) {
        if available.contains(&backend) && !chain.contains(&backend) {
            chain.push(backend);
        }
    }

    let mut chain = Vec::new();
    match requested {
        H264EncoderBackend::X264 | H264EncoderBackend::OpenH264 => push(&mut chain, available, requested),
        H264EncoderBackend::Auto | H264EncoderBackend::FutureHardware => {}
    }
    push(&mut chain, available, H264EncoderBackend::preferred_backend());
    for &backend in available {
        push(&mut chain, available, backend);
    }
    chain
}

/// Resolve `requested` against `available` to the first backend that would
/// be tried, or `None` when no backend is available.
pub fn resolve_h264_encoder_backend(requested: H264EncoderBackend, available: &[H264EncoderBackend]) -> Option<H264EncoderBackend> {
    h264_encoder_fallback_chain(requested, available)
        .into_iter()
        .next()
}

/// A dashboard encoder behind the selection interface.
pub type DashboardH264Encoder = Box<dyn H264Encoder + Send>;

/// Create a dashboard encoder for `requested`, falling back through the CPU
/// chain when the requested backend is unavailable or fails to construct.
/// Returns the encoder and the backend that was actually constructed.
pub fn create_dashboard_h264_encoder(
    width: i32,
    height: i32,
    fps: i32,
    requested: H264EncoderBackend,
) -> Result<(DashboardH264Encoder, H264EncoderBackend), H264FrameBufferError> {
    let chain = h264_encoder_fallback_chain(requested, available_h264_encoder_backends());
    if chain.is_empty() {
        return Err(H264FrameBufferError::NoAvailableBackend(requested.as_str()));
    }
    if chain[0] != requested && requested != H264EncoderBackend::Auto {
        warn!(
            "H264 encoder backend {} unavailable; falling back to {}",
            requested.as_str(),
            chain[0].as_str()
        );
    }

    let mut last_err = None;
    for backend in chain {
        #[allow(unreachable_patterns)]
        let created: Result<DashboardH264Encoder, H264FrameBufferError> = match backend {
            #[cfg(feature = "x264")]
            H264EncoderBackend::X264 => X264FrameBuffer::new(width, height, fps).map(|encoder| Box::new(encoder) as DashboardH264Encoder),
            #[cfg(feature = "openh264")]
            H264EncoderBackend::OpenH264 => {
                OpenH264FrameBuffer::new(width, height, fps).map(|encoder| Box::new(encoder) as DashboardH264Encoder)
            }
            _ => Err(H264FrameBufferError::NoAvailableBackend(backend.as_str())),
        };
        match created {
            Ok(encoder) => return Ok((encoder, backend)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or(H264FrameBufferError::NoAvailableBackend(requested.as_str())))
}

/// Create a dashboard encoder for the preferred CPU backend (`Auto`).
pub fn create_default_dashboard_h264_encoder(
    width: i32,
    height: i32,
    fps: i32,
) -> Result<(DashboardH264Encoder, H264EncoderBackend), H264FrameBufferError> {
    create_dashboard_h264_encoder(width, height, fps, H264EncoderBackend::Auto)
}

/// Deterministic offline fixture encoder implementing the dashboard
/// contract without any codec library.
///
/// Emits synthetic (not decodable) Annex-B packets: SPS+PPS headers from
/// [`H264Encoder::get_headers`], and exactly one IDR NAL per
/// [`H264Encoder::update_rgba`] call whose payload is a hash of the input
/// frame. Payload bytes are mapped into `0x20..=0x7e` so a fixture packet
/// can never contain an accidental Annex-B start code. Intended for
/// mock/fixture contract tests only; it makes no hardware or production
/// claim.
pub struct MockH264Encoder {
    width: i32,
    height: i32,
    headers: BytesMut,
    fail_encode: bool,
}

impl MockH264Encoder {
    pub fn new(width: i32, height: i32, fps: i32) -> Self {
        fn fixture_byte(byte: u8) -> u8 {
            0x20 + (byte % 0x5f)
        }

        let (width_hi, width_lo) = ((width >> 8) as u8, width as u8);
        let (height_hi, height_lo) = ((height >> 8) as u8, height as u8);
        let mut headers = BytesMut::new();
        // SPS (type 7), then PPS (type 8), each with an Annex-B start code.
        headers.extend_from_slice(&[
            0,
            0,
            0,
            1,
            0x67,
            fixture_byte(width_hi),
            fixture_byte(width_lo),
            fixture_byte(height_hi),
            fixture_byte(height_lo),
            fixture_byte(fps as u8),
        ]);
        headers.extend_from_slice(&[0, 0, 0, 1, 0x68, fixture_byte(width_lo ^ height_lo), fixture_byte(fps as u8)]);

        Self {
            width,
            height,
            headers,
            fail_encode: false,
        }
    }

    /// A mock whose `update_rgba` always fails, for error-path tests.
    pub fn failing(width: i32, height: i32, fps: i32) -> Self {
        Self {
            fail_encode: true,
            ..Self::new(width, height, fps)
        }
    }
}

impl H264Encoder for MockH264Encoder {
    fn update_rgba(&mut self, rgba: &[u8], out: &mut BytesMut) -> Result<(), H264FrameBufferError> {
        if self.fail_encode {
            return Err(H264FrameBufferError::MockEncoder("encode failed (fixture)"));
        }
        let expected_len = self.width as usize * self.height as usize * 4;
        if rgba.len() != expected_len {
            return Err(H264FrameBufferError::MockEncoder("RGBA input has wrong length for dimensions"));
        }

        // FNV-1a over the input frame; identical frames hash identically,
        // like a stateless IDR encode.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &byte in rgba {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }

        out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        for shift in (0..8).map(|i| 56 - 8 * i) {
            out.extend_from_slice(&[0x20 + (((hash >> shift) as u8) % 0x5f)]);
        }
        Ok(())
    }

    fn get_headers(&mut self, out: &mut BytesMut) -> Result<(), H264FrameBufferError> {
        out.extend_from_slice(&self.headers);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::*;
    use crate::H264_ENCODER_BACKEND;

    fn annexb_nal_types(data: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut offset = 0;
        while offset + 3 <= data.len() {
            let prefix_len = if data[offset..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if data[offset..].starts_with(&[0, 0, 1]) {
                3
            } else {
                offset += 1;
                continue;
            };
            let header = data[offset + prefix_len];
            assert_eq!(header & 0x80, 0, "forbidden_zero_bit must be 0");
            types.push(header & 0x1f);
            offset += prefix_len + 1;
        }
        types
    }

    #[test]
    fn backend_names_are_stable_for_cache_keys() {
        assert_eq!(H264EncoderBackend::X264.as_str(), "x264");
        assert_eq!(H264EncoderBackend::OpenH264.as_str(), "openh264");
        assert_eq!(H264EncoderBackend::Auto.as_str(), "auto");
        assert_eq!(H264EncoderBackend::FutureHardware.as_str(), "future-hardware");
    }

    #[test]
    fn preferred_backend_matches_legacy_compile_time_choice() {
        assert_eq!(H264EncoderBackend::preferred_backend().as_str(), H264_ENCODER_BACKEND);
        assert_eq!(H264EncoderBackend::default(), H264EncoderBackend::preferred_backend());
    }

    #[test]
    fn auto_resolves_to_preferred_available_backend() {
        let available = [H264EncoderBackend::X264, H264EncoderBackend::OpenH264];
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::Auto, &available),
            Some(H264EncoderBackend::preferred_backend())
        );
        // With only the non-preferred backend compiled in, Auto uses it.
        let only_openh264 = [H264EncoderBackend::OpenH264];
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::Auto, &only_openh264),
            Some(H264EncoderBackend::OpenH264)
        );
    }

    #[test]
    fn future_hardware_request_falls_back_to_cpu() {
        // Offline placeholder: never resolves to itself, never needs a device.
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::FutureHardware, &[H264EncoderBackend::X264]),
            Some(H264EncoderBackend::X264)
        );
        assert_eq!(
            resolve_h264_encoder_backend(
                H264EncoderBackend::FutureHardware,
                &[H264EncoderBackend::OpenH264, H264EncoderBackend::X264]
            ),
            Some(H264EncoderBackend::preferred_backend())
        );
        assert_eq!(resolve_h264_encoder_backend(H264EncoderBackend::FutureHardware, &[]), None);
    }

    #[test]
    fn unavailable_requested_backend_falls_back_to_available_cpu() {
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::OpenH264, &[H264EncoderBackend::X264]),
            Some(H264EncoderBackend::X264)
        );
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::X264, &[H264EncoderBackend::OpenH264]),
            Some(H264EncoderBackend::OpenH264)
        );
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::X264, &[H264EncoderBackend::X264]),
            Some(H264EncoderBackend::X264)
        );
        assert_eq!(resolve_h264_encoder_backend(H264EncoderBackend::Auto, &[]), None);
    }

    #[test]
    fn mock_headers_are_sps_then_pps_only() {
        let mut encoder = MockH264Encoder::new(320, 240, 30);
        let mut headers = BytesMut::new();
        encoder.get_headers(&mut headers).unwrap();
        assert_eq!(annexb_nal_types(&headers), vec![7, 8]);

        // Headers are stable across calls (matching SPS/PPS semantics).
        let mut again = BytesMut::new();
        encoder.get_headers(&mut again).unwrap();
        assert_eq!(headers, again);
    }

    #[test]
    fn mock_frame_is_a_single_independent_idr() {
        let (width, height): (usize, usize) = (320, 240);
        let mut encoder = MockH264Encoder::new(width as i32, height as i32, 30);
        let rgba = vec![0x5a; width * height * 4];

        let mut first = BytesMut::new();
        encoder.update_rgba(&rgba, &mut first).unwrap();
        assert_eq!(annexb_nal_types(&first), vec![5]);

        // A second identical frame is again a standalone IDR (no P slices)
        // and, for this stateless fixture, produces identical bytes.
        let mut second = BytesMut::new();
        encoder.update_rgba(&rgba, &mut second).unwrap();
        assert_eq!(annexb_nal_types(&second), vec![5]);
        assert_eq!(first, second);

        // Different input produces a different packet.
        let mut other = BytesMut::new();
        encoder
            .update_rgba(&vec![0xa5; width * height * 4], &mut other)
            .unwrap();
        assert_ne!(first, other);
    }

    #[test]
    fn mock_rejects_wrong_sized_input_and_failing_mock_errors() {
        let mut encoder = MockH264Encoder::new(320, 240, 30);
        let mut out = BytesMut::new();
        assert!(matches!(
            encoder.update_rgba(&[0u8; 4], &mut out),
            Err(H264FrameBufferError::MockEncoder(_))
        ));
        assert!(out.is_empty(), "failed encodes must not append a packet");

        let mut failing = MockH264Encoder::failing(320, 240, 30);
        let mut out = BytesMut::new();
        assert!(matches!(
            failing.update_rgba(&vec![0u8; 320 * 240 * 4], &mut out),
            Err(H264FrameBufferError::MockEncoder(_))
        ));
    }

    #[test]
    #[cfg(feature = "x264")]
    fn factory_future_hardware_request_yields_cpu_fallback_encoder() {
        let (mut encoder, effective) = create_dashboard_h264_encoder(320, 240, 30, H264EncoderBackend::FutureHardware).unwrap();
        assert_ne!(effective, H264EncoderBackend::FutureHardware);
        assert!(
            matches!(effective, H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "fallback must construct a compiled CPU backend"
        );

        let mut headers = BytesMut::new();
        encoder.get_headers(&mut headers).unwrap();
        assert_eq!(annexb_nal_types(&headers), vec![7, 8]);

        let mut frame = BytesMut::new();
        encoder
            .update_rgba(&vec![0u8; 320 * 240 * 4], &mut frame)
            .unwrap();
        assert!(!frame.is_empty());
        assert!(
            annexb_nal_types(&frame).contains(&5),
            "dashboard frames must be independently decodable IDRs"
        );
    }
}
