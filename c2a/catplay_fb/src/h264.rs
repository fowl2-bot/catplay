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
//! and selection never accesses a device. The `cedrus-v4l2` backend is a
//! selection seam whose availability comes from an injected
//! [`CedrusV4l2Probe`] (a host-testable fake in tests): without one, or when
//! it fails to probe or construct, selection falls back to the CPU chain and
//! reports the CPU effective backend. `future-hardware` stays an offline
//! placeholder that can never be an effective backend or enter a cache key.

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
    #[error("Cedrus V4L2: {0}")]
    CedrusV4l2(#[from] CedrusV4l2Error),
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
    /// Cedrus V4L2 M2M hardware encoder. Availability is runtime-probed
    /// through an injected [`CedrusV4l2Probe`]; with no probe (the default in
    /// this offline slice) it is never available and never opens a device.
    CedrusV4l2,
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
            Self::CedrusV4l2 => "cedrus-v4l2",
            Self::FutureHardware => "future-hardware",
        }
    }

    /// Whether this value names a concrete constructed encoder and may be
    /// recorded as the effective backend (for example in a keyframe cache
    /// key). `Auto` is a request alias and `FutureHardware` is an offline
    /// placeholder, so neither is ever an effective backend.
    pub const fn is_effective_backend(&self) -> bool {
        matches!(self, Self::X264 | Self::OpenH264 | Self::CedrusV4l2)
    }
}

/// Keyframe cache encoder identity in the established
/// `"<backend>-carplay-v1:fps=<n>"` format for a constructed backend.
///
/// Returns `None` for request aliases and placeholders (`auto`,
/// `future-hardware`), so a placeholder can never enter a real cache key.
pub fn keyframe_cache_encoder_config(backend: H264EncoderBackend, fps: i32) -> Option<String> {
    backend
        .is_effective_backend()
        .then(|| format!("{}-carplay-v1:fps={}", backend.as_str(), fps))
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

/// Failure reported by the [`CedrusV4l2Probe`] device boundary.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CedrusV4l2Error {
    #[error("cedrus v4l2 device probe failed: {0}")]
    Probe(&'static str),
    #[error("cedrus v4l2 encoder construction failed: {0}")]
    Construct(&'static str),
}

/// Host-testable boundary for the Cedrus V4L2 hardware encoder backend.
///
/// This crate ships no device implementation: production code would probe and
/// open the V4L2 M2M device behind this trait, while tests inject fakes. The
/// trait itself performs no device access, V4L2 ioctl or `/dev/video*` open.
pub trait CedrusV4l2Probe {
    /// Report whether a usable Cedrus V4L2 H264 encoder device is present.
    fn probe(&mut self) -> Result<(), CedrusV4l2Error>;

    /// Open and configure the encoder for a dashboard stream.
    fn create_encoder(&mut self, width: i32, height: i32, fps: i32) -> Result<DashboardH264Encoder, CedrusV4l2Error>;
}

/// Probe-aware backend availability: the compiled CPU backends plus
/// `cedrus-v4l2` when `cedrus_probe` reports a usable device.
///
/// The Cedrus backend is appended after the CPU backends so `Auto` keeps its
/// existing CPU-first preference; an explicit `CedrusV4l2` request still tries
/// the device first. A probe failure leaves only the CPU backends.
pub fn available_h264_encoder_backends_with_probe(cedrus_probe: Option<&mut dyn CedrusV4l2Probe>) -> Vec<H264EncoderBackend> {
    let mut available = available_h264_encoder_backends().to_vec();
    if let Some(mut probe) = cedrus_probe {
        match probe.probe() {
            Ok(()) => available.push(H264EncoderBackend::CedrusV4l2),
            Err(err) => warn!("Cedrus V4L2 H264 encoder probe failed ({err}); using CPU backends"),
        }
    }
    available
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
        H264EncoderBackend::X264 | H264EncoderBackend::OpenH264 | H264EncoderBackend::CedrusV4l2 => push(&mut chain, available, requested),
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
    create_dashboard_h264_encoder_with_probe(width, height, fps, requested, None)
}

/// Probe-aware variant of [`create_dashboard_h264_encoder`].
///
/// `cedrus_probe` is the only source of `cedrus-v4l2` availability: it is
/// probed once, and the device encoder is only constructed when that backend
/// is actually tried. A probe or construction failure continues down the
/// fallback chain, so with a CPU backend compiled in the caller receives a
/// CPU encoder and the CPU effective backend. The effective backend is never
/// `Auto` or `FutureHardware`.
pub fn create_dashboard_h264_encoder_with_probe(
    width: i32,
    height: i32,
    fps: i32,
    requested: H264EncoderBackend,
    mut cedrus_probe: Option<&mut dyn CedrusV4l2Probe>,
) -> Result<(DashboardH264Encoder, H264EncoderBackend), H264FrameBufferError> {
    // Probe once, then keep the probe for a possible device construction.
    let cedrus_available = match cedrus_probe.as_mut() {
        Some(probe) => match probe.probe() {
            Ok(()) => true,
            Err(err) => {
                warn!("Cedrus V4L2 H264 encoder probe failed ({err}); using CPU backends");
                false
            }
        },
        None => false,
    };
    let mut available = available_h264_encoder_backends().to_vec();
    if cedrus_available {
        available.push(H264EncoderBackend::CedrusV4l2);
    }
    let chain = h264_encoder_fallback_chain(requested, &available);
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
            H264EncoderBackend::CedrusV4l2 => match cedrus_probe.as_deref_mut() {
                Some(probe) => probe
                    .create_encoder(width, height, fps)
                    .map_err(H264FrameBufferError::from),
                None => Err(H264FrameBufferError::NoAvailableBackend(backend.as_str())),
            },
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

    /// Host-testable fake for the Cedrus device boundary: no device, no
    /// ioctl, just scripted probe/construct outcomes.
    struct FakeCedrusProbe {
        probe_error: Option<CedrusV4l2Error>,
        create_error: Option<CedrusV4l2Error>,
        probe_calls: usize,
        create_calls: usize,
    }

    impl FakeCedrusProbe {
        fn available() -> Self {
            Self {
                probe_error: None,
                create_error: None,
                probe_calls: 0,
                create_calls: 0,
            }
        }

        fn probe_fails() -> Self {
            Self {
                probe_error: Some(CedrusV4l2Error::Probe("no cedrus device (fixture)")),
                ..Self::available()
            }
        }

        fn construct_fails() -> Self {
            Self {
                create_error: Some(CedrusV4l2Error::Construct("streamon failed (fixture)")),
                ..Self::available()
            }
        }
    }

    impl CedrusV4l2Probe for FakeCedrusProbe {
        fn probe(&mut self) -> Result<(), CedrusV4l2Error> {
            self.probe_calls += 1;
            match &self.probe_error {
                Some(err) => Err(err.clone()),
                None => Ok(()),
            }
        }

        fn create_encoder(&mut self, width: i32, height: i32, fps: i32) -> Result<DashboardH264Encoder, CedrusV4l2Error> {
            self.create_calls += 1;
            match &self.create_error {
                Some(err) => Err(err.clone()),
                None => Ok(Box::new(MockH264Encoder::new(width, height, fps))),
            }
        }
    }

    fn assert_dashboard_encoder_contract(encoder: &mut DashboardH264Encoder) {
        let mut headers = BytesMut::new();
        encoder.get_headers(&mut headers).unwrap();
        assert_eq!(annexb_nal_types(&headers), vec![7, 8]);

        let mut frame = BytesMut::new();
        encoder
            .update_rgba(&vec![0x42; 320 * 240 * 4], &mut frame)
            .unwrap();
        assert_eq!(
            annexb_nal_types(&frame),
            vec![5],
            "dashboard frames must be single independent IDRs"
        );
    }

    #[test]
    fn backend_names_are_stable_for_cache_keys() {
        assert_eq!(H264EncoderBackend::X264.as_str(), "x264");
        assert_eq!(H264EncoderBackend::OpenH264.as_str(), "openh264");
        assert_eq!(H264EncoderBackend::CedrusV4l2.as_str(), "cedrus-v4l2");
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
    fn cedrus_v4l2_is_unavailable_without_an_injected_probe() {
        // Offline default: no probe is ever consulted and no device is opened.
        let available = available_h264_encoder_backends_with_probe(None);
        assert_eq!(available, available_h264_encoder_backends());
        assert!(!available.contains(&H264EncoderBackend::CedrusV4l2));
        assert_ne!(
            resolve_h264_encoder_backend(H264EncoderBackend::CedrusV4l2, &available),
            Some(H264EncoderBackend::CedrusV4l2)
        );
    }

    #[test]
    fn cedrus_probe_success_selects_cedrus_v4l2_backend() {
        let mut probe = FakeCedrusProbe::available();
        let available = available_h264_encoder_backends_with_probe(Some(&mut probe));
        assert!(available.contains(&H264EncoderBackend::CedrusV4l2));
        assert!(
            !available.contains(&H264EncoderBackend::FutureHardware),
            "a device probe must not make the offline placeholder available"
        );
        assert_eq!(
            resolve_h264_encoder_backend(H264EncoderBackend::CedrusV4l2, &available),
            Some(H264EncoderBackend::CedrusV4l2)
        );
        assert_eq!(probe.probe_calls, 1);

        let (mut encoder, effective) =
            create_dashboard_h264_encoder_with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();
        assert_eq!(effective, H264EncoderBackend::CedrusV4l2);
        assert_eq!(probe.probe_calls, 2, "the factory probes once per factory call");
        assert_eq!(probe.create_calls, 1);
        assert_dashboard_encoder_contract(&mut encoder);
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn cedrus_probe_failure_falls_back_to_cpu_encoder_and_backend() {
        let mut probe = FakeCedrusProbe::probe_fails();
        let (mut encoder, effective) =
            create_dashboard_h264_encoder_with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();

        assert!(
            matches!(effective, H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "probe failure must report a CPU effective backend, got {effective:?}"
        );
        assert!(effective.is_effective_backend());
        assert_eq!(probe.probe_calls, 1);
        assert_eq!(probe.create_calls, 0, "a failed probe must not construct the device encoder");
        assert_dashboard_encoder_contract(&mut encoder);
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn cedrus_construct_failure_falls_back_to_cpu_encoder_and_backend() {
        let mut probe = FakeCedrusProbe::construct_fails();
        let (mut encoder, effective) =
            create_dashboard_h264_encoder_with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();

        assert!(
            matches!(effective, H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "construct failure must report a CPU effective backend, got {effective:?}"
        );
        assert!(effective.is_effective_backend());
        assert_eq!(probe.probe_calls, 1);
        assert_eq!(probe.create_calls, 1, "the probed device is tried before falling back");
        assert_dashboard_encoder_contract(&mut encoder);
    }

    #[test]
    fn placeholders_never_enter_real_cache_keys() {
        assert!(!H264EncoderBackend::Auto.is_effective_backend());
        assert!(!H264EncoderBackend::FutureHardware.is_effective_backend());
        assert_eq!(keyframe_cache_encoder_config(H264EncoderBackend::Auto, 30), None);
        assert_eq!(keyframe_cache_encoder_config(H264EncoderBackend::FutureHardware, 30), None);

        for backend in [
            H264EncoderBackend::X264,
            H264EncoderBackend::OpenH264,
            H264EncoderBackend::CedrusV4l2,
        ] {
            assert!(backend.is_effective_backend());
            let config = keyframe_cache_encoder_config(backend, 30).unwrap();
            assert_eq!(config, format!("{}-carplay-v1:fps=30", backend.as_str()));
            assert!(!config.contains("future-hardware"));
        }
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn factory_effective_backend_is_never_a_placeholder() {
        for requested in [
            H264EncoderBackend::Auto,
            H264EncoderBackend::X264,
            H264EncoderBackend::OpenH264,
            H264EncoderBackend::CedrusV4l2,
            H264EncoderBackend::FutureHardware,
        ] {
            let mut probe = FakeCedrusProbe::available();
            let (_, effective) = create_dashboard_h264_encoder_with_probe(320, 240, 30, requested, Some(&mut probe)).unwrap();
            assert!(effective.is_effective_backend(), "request {requested:?} reported {effective:?}");
            assert_ne!(effective, H264EncoderBackend::FutureHardware);
        }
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
        assert!(effective.is_effective_backend(), "future-hardware must never be effective");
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
