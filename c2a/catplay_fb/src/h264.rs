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
//!
//! Driver-contract negotiation for `cedrus-v4l2` is
//! [`negotiate_cedrus_v4l2_contract`]: the injected probe reports the driver's
//! output-queue format and control support, and the pure negotiation forces one
//! IDR per input (`GOP_SIZE = 1`, or `FORCE_KEY_FRAME` per frame when GOP size
//! is unavailable), a single slice and no frame skip, while honoring the
//! driver-reported `bytesperline`/`sizeimage` with the required RGBA (64-byte)
//! and NV12 (16-byte) row alignments. A contract the driver cannot satisfy
//! fails closed, so selection stays on the CPU chain.
//!
//! The device life cycle is owned by [`CedrusV4l2Stream`]: driver polls are
//! bounded by [`CedrusV4l2PollBudget`], and teardown releases the stream
//! exactly once (STREAMOFF on both queues, munmap every buffer, close) from
//! `shutdown` or `Drop`. [`FencedH264Encoder`] wraps a selected encoder and,
//! when the hardware backend fails, drops it, builds the CPU encoder, starts a
//! new stream generation and publishes the CPU effective backend before
//! retrying the frame, so the caller can refresh its keyframe cache key before
//! the next lookup.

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

/// Failure reported by the [`CedrusV4l2Probe`] device boundary and the
/// [`CedrusV4l2Stream`] lifecycle.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CedrusV4l2Error {
    #[error("cedrus v4l2 device probe failed: {0}")]
    Probe(&'static str),
    #[error("cedrus v4l2 encoder construction failed: {0}")]
    Construct(&'static str),
    #[error("cedrus v4l2 driver contract unsupported: {0}")]
    UnsupportedContract(&'static str),
    #[error("cedrus v4l2 driver-reported format invalid: {0}")]
    InvalidFormat(&'static str),
    #[error("cedrus v4l2 device error: {0}")]
    Device(&'static str),
    #[error("cedrus v4l2 buffer error: {0}")]
    Buffer(&'static str),
    #[error("cedrus v4l2 poll timed out after {attempts} attempts ({timeout_ms} ms budget)")]
    PollTimeout { attempts: u32, timeout_ms: u64 },
}

/// Raw-frame pixel format of the Cedrus V4L2 output queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CedrusV4l2PixelFormat {
    /// 32-bit RGBA, four bytes per pixel.
    Rgba32,
    /// 8-bit YUV 4:2:0 semi-planar (NV12).
    Nv12,
}

impl CedrusV4l2PixelFormat {
    /// Stable format name for diagnostics and receipts.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Rgba32 => "rgba32",
            Self::Nv12 => "nv12",
        }
    }

    /// Required driver `bytesperline` alignment in bytes. The dashboard
    /// composition path requires RGBA rows on 64-byte boundaries and NV12 rows
    /// on 16-byte boundaries.
    pub const fn bytesperline_alignment(&self) -> u32 {
        match self {
            Self::Rgba32 => 64,
            Self::Nv12 => 16,
        }
    }

    /// Smallest `bytesperline` that can hold `width` pixels.
    fn min_bytesperline(&self, width: u32) -> Option<u32> {
        match self {
            Self::Rgba32 => width.checked_mul(4),
            Self::Nv12 => Some(width),
        }
    }

    /// Smallest `sizeimage` for a `bytesperline` x `height` buffer.
    fn min_sizeimage(&self, bytesperline: u32, height: u32) -> Option<u32> {
        match self {
            Self::Rgba32 => bytesperline.checked_mul(height),
            Self::Nv12 => {
                // Luma plane plus one interleaved chroma plane of half the
                // height (rounded up for odd heights).
                let chroma_rows = height.checked_add(1)?.checked_div(2)?;
                bytesperline
                    .checked_mul(height)?
                    .checked_add(bytesperline.checked_mul(chroma_rows)?)
            }
        }
    }
}

/// A V4L2 queue format as reported by the driver: pixel format, coded size,
/// stride (`bytesperline`) and buffer size (`sizeimage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CedrusV4l2Format {
    pub pixel_format: CedrusV4l2PixelFormat,
    pub width: u32,
    pub height: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
}

impl CedrusV4l2Format {
    /// Validate this driver-reported format for a `width` x `height` stream and
    /// return the layout the encoder will use.
    ///
    /// The driver's `bytesperline`/`sizeimage` are honored when they are
    /// aligned and large enough; otherwise they are rounded up to the required
    /// alignment and minimum size. The reported stride is never reduced
    /// because the driver lays out its buffers with that stride.
    pub fn negotiated(&self, width: u32, height: u32) -> Result<Self, CedrusV4l2Error> {
        if width == 0 || height == 0 {
            return Err(CedrusV4l2Error::InvalidFormat("frame dimensions must be non-zero"));
        }
        if self.width != width || self.height != height {
            return Err(CedrusV4l2Error::InvalidFormat(
                "driver-reported dimensions differ from the requested stream",
            ));
        }
        if self.bytesperline == 0 {
            return Err(CedrusV4l2Error::InvalidFormat("driver reported a zero bytesperline"));
        }
        if self.sizeimage == 0 {
            return Err(CedrusV4l2Error::InvalidFormat("driver reported a zero sizeimage"));
        }
        let min_bytesperline = self
            .pixel_format
            .min_bytesperline(width)
            .ok_or(CedrusV4l2Error::InvalidFormat("bytesperline overflows"))?;
        let bytesperline = align_up(self.bytesperline.max(min_bytesperline), self.pixel_format.bytesperline_alignment())
            .ok_or(CedrusV4l2Error::InvalidFormat("bytesperline overflows alignment"))?;
        let min_sizeimage = self
            .pixel_format
            .min_sizeimage(bytesperline, height)
            .ok_or(CedrusV4l2Error::InvalidFormat("sizeimage overflows"))?;
        Ok(Self {
            bytesperline,
            sizeimage: self.sizeimage.max(min_sizeimage),
            ..*self
        })
    }
}

/// Round `value` up to `alignment` (a power of two), or `None` on overflow.
fn align_up(value: u32, alignment: u32) -> Option<u32> {
    debug_assert!(alignment.is_power_of_two());
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
}

/// Encoder controls the dashboard contract needs the driver to expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CedrusV4l2Control {
    /// `V4L2_CID_MPEG_VIDEO_GOP_SIZE` can be set to 1 (every frame an IDR).
    GopSize,
    /// `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME` can be pressed before each input.
    ForceKeyFrame,
    /// Slice count can be pinned to exactly one slice per frame.
    SingleSlice,
    /// Frame skipping can be disabled.
    DisableFrameSkip,
}

/// Host-testable report of what a Cedrus V4L2 driver exposes for a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CedrusV4l2DriverCaps {
    /// Output (raw frame) queue format reported by the driver.
    pub output_format: CedrusV4l2Format,
    /// Controls that can be constrained to satisfy the dashboard contract.
    pub controls: Vec<CedrusV4l2Control>,
}

impl CedrusV4l2DriverCaps {
    /// Whether the driver can constrain `control` as the contract requires.
    pub fn supports(&self, control: CedrusV4l2Control) -> bool {
        self.controls.contains(&control)
    }
}

/// Control that guarantees exactly one IDR per input frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CedrusV4l2KeyframeControl {
    /// `GOP_SIZE = 1` set once for the stream: every frame is an IDR.
    GopSize,
    /// `FORCE_KEY_FRAME` pressed before every input.
    ForceKeyFrame,
}

/// A control write derived from a negotiated [`CedrusV4l2Contract`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CedrusV4l2ControlValue {
    /// `V4L2_CID_MPEG_VIDEO_GOP_SIZE` value.
    GopSize(u32),
    /// `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME`: press before each input.
    ForceKeyFrame,
    /// `V4L2_CID_MPEG_VIDEO_MULTI_SLICE_MODE`/`SLICE_MAX` slice count.
    SlicesPerFrame(u32),
    /// Whether frame skipping is enabled.
    FrameSkip(bool),
}

/// Negotiated Cedrus V4L2 driver contract for one dashboard stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CedrusV4l2Contract {
    /// Keyframe control selected to force one IDR per input.
    pub keyframe: CedrusV4l2KeyframeControl,
    /// Slices pinned per frame (one).
    pub slices_per_frame: u32,
    /// Whether the driver may skip frames (disabled).
    pub frame_skip: bool,
    /// Validated output-queue format.
    pub output_format: CedrusV4l2Format,
}

impl CedrusV4l2Contract {
    /// Ordered control writes that realize this contract on the driver.
    pub fn controls(&self) -> Vec<CedrusV4l2ControlValue> {
        vec![
            match self.keyframe {
                CedrusV4l2KeyframeControl::GopSize => CedrusV4l2ControlValue::GopSize(1),
                CedrusV4l2KeyframeControl::ForceKeyFrame => CedrusV4l2ControlValue::ForceKeyFrame,
            },
            CedrusV4l2ControlValue::SlicesPerFrame(self.slices_per_frame),
            CedrusV4l2ControlValue::FrameSkip(self.frame_skip),
        ]
    }

    /// Whether every input must press `FORCE_KEY_FRAME` before encoding.
    pub fn forces_key_frame_per_frame(&self) -> bool {
        self.keyframe == CedrusV4l2KeyframeControl::ForceKeyFrame
    }
}

/// Host-testable boundary for the Cedrus V4L2 hardware encoder backend.
///
/// This crate ships no device implementation: production code would probe,
/// report and open the V4L2 M2M device behind this trait, while tests inject
/// fakes. The trait itself performs no device access, V4L2 ioctl or
/// `/dev/video*` open.
pub trait CedrusV4l2Probe {
    /// Report whether a usable Cedrus V4L2 H264 encoder device is present.
    fn probe(&mut self) -> Result<(), CedrusV4l2Error>;

    /// Report the driver's output-queue format and encoder control support for
    /// a `width` x `height` stream. Contract negotiation decides the
    /// configuration; the driver only reports what it can do.
    fn driver_caps(&mut self, width: i32, height: i32) -> Result<CedrusV4l2DriverCaps, CedrusV4l2Error>;

    /// Open and configure the encoder using a negotiated contract.
    fn create_encoder(&mut self, contract: &CedrusV4l2Contract, fps: i32) -> Result<DashboardH264Encoder, CedrusV4l2Error>;
}

/// Negotiate the Cedrus V4L2 driver contract for a `width` x `height`
/// dashboard stream.
///
/// The dashboard contract needs exactly one IDR per input, a single slice per
/// frame and no frame skipping. `GOP_SIZE = 1` is preferred when available
/// (one stream-wide setting); otherwise `FORCE_KEY_FRAME` is pressed per frame.
/// The driver-reported [`CedrusV4l2Format`] is validated and adjusted by
/// [`CedrusV4l2Format::negotiated`]. Fails closed with
/// [`CedrusV4l2Error::UnsupportedContract`] when the driver cannot satisfy the
/// contract, so backend selection falls back to a CPU encoder.
pub fn negotiate_cedrus_v4l2_contract(width: i32, height: i32, caps: &CedrusV4l2DriverCaps) -> Result<CedrusV4l2Contract, CedrusV4l2Error> {
    let width = u32::try_from(width).ok().filter(|width| *width > 0);
    let height = u32::try_from(height).ok().filter(|height| *height > 0);
    let (Some(width), Some(height)) = (width, height) else {
        return Err(CedrusV4l2Error::UnsupportedContract("frame dimensions must be positive"));
    };

    let keyframe = if caps.supports(CedrusV4l2Control::GopSize) {
        CedrusV4l2KeyframeControl::GopSize
    } else if caps.supports(CedrusV4l2Control::ForceKeyFrame) {
        CedrusV4l2KeyframeControl::ForceKeyFrame
    } else {
        return Err(CedrusV4l2Error::UnsupportedContract(
            "driver supports neither GOP_SIZE=1 nor FORCE_KEY_FRAME",
        ));
    };
    if !caps.supports(CedrusV4l2Control::SingleSlice) {
        return Err(CedrusV4l2Error::UnsupportedContract("driver cannot pin a single slice per frame"));
    }
    if !caps.supports(CedrusV4l2Control::DisableFrameSkip) {
        return Err(CedrusV4l2Error::UnsupportedContract("driver cannot disable frame skipping"));
    }

    Ok(CedrusV4l2Contract {
        keyframe,
        slices_per_frame: 1,
        frame_skip: false,
        output_format: caps.output_format.negotiated(width, height)?,
    })
}

/// One queue of the Cedrus V4L2 memory-to-memory encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CedrusV4l2Queue {
    /// Raw RGBA/NV12 frames queued by the encoder.
    Output,
    /// Encoded H.264 bitstream dequeued by the encoder.
    Capture,
}

impl CedrusV4l2Queue {
    /// Both queues in teardown order (output first, then capture).
    pub const ALL: [Self; 2] = [Self::Output, Self::Capture];

    /// Stable queue name for diagnostics and the driver log.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Capture => "capture",
        }
    }
}

/// A driver buffer mapped into the encoder's address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CedrusV4l2Buffer {
    pub queue: CedrusV4l2Queue,
    pub index: u32,
}

impl CedrusV4l2Buffer {
    pub const fn new(queue: CedrusV4l2Queue, index: u32) -> Self {
        Self { queue, index }
    }
}

/// Result of one non-blocking driver poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CedrusV4l2PollEvent {
    /// A buffer is ready on the polled queue.
    Ready,
    /// Nothing ready yet; poll again while the budget allows.
    Pending,
}

/// Bounded poll budget: a wall-clock timeout and a hard attempt cap.
///
/// Both bounds matter: the timeout stops a poll loop once the clock advances,
/// and `max_attempts` guarantees termination even if the clock never does (for
/// example a stalled monotonic source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CedrusV4l2PollBudget {
    /// Total time budget for one poll operation, in milliseconds.
    pub timeout_ms: u64,
    /// Maximum number of driver polls before giving up.
    pub max_attempts: u32,
}

impl CedrusV4l2PollBudget {
    pub const fn new(timeout_ms: u64, max_attempts: u32) -> Self {
        Self { timeout_ms, max_attempts }
    }
}

impl Default for CedrusV4l2PollBudget {
    fn default() -> Self {
        Self::new(250, 50)
    }
}

/// Poll until the driver reports [`CedrusV4l2PollEvent::Ready`], bounded by
/// `budget`.
///
/// `now_ms` is an injected monotonic clock in milliseconds, so host tests are
/// deterministic. Returns [`CedrusV4l2Error::PollTimeout`] when `timeout_ms`
/// elapses or `max_attempts` polls are spent, and propagates driver errors
/// immediately without retrying.
pub fn poll_bounded_with_clock(
    budget: CedrusV4l2PollBudget,
    mut poll: impl FnMut() -> Result<CedrusV4l2PollEvent, CedrusV4l2Error>,
    mut now_ms: impl FnMut() -> u64,
) -> Result<(), CedrusV4l2Error> {
    let started_ms = now_ms();
    for attempt in 1..=budget.max_attempts {
        match poll()? {
            CedrusV4l2PollEvent::Ready => return Ok(()),
            CedrusV4l2PollEvent::Pending => {
                let elapsed_ms = now_ms().saturating_sub(started_ms);
                if elapsed_ms >= budget.timeout_ms {
                    return Err(CedrusV4l2Error::PollTimeout {
                        attempts: attempt,
                        timeout_ms: budget.timeout_ms,
                    });
                }
            }
        }
    }
    Err(CedrusV4l2Error::PollTimeout {
        attempts: budget.max_attempts,
        timeout_ms: budget.timeout_ms,
    })
}

/// Host-testable lifecycle boundary for one opened Cedrus V4L2 M2M encoder.
///
/// This crate ships no device implementation: a production implementation
/// would own the output/capture fds and issue the real V4L2 ioctls, while host
/// tests inject fakes. Implementations must treat STREAMOFF on a queue that is
/// not streaming as success (the driver reports `EINVAL`), because teardown
/// always stops both queues.
pub trait CedrusV4l2Device {
    /// Start streaming on `queue`.
    fn stream_on(&mut self, queue: CedrusV4l2Queue) -> Result<(), CedrusV4l2Error>;
    /// Stop streaming on `queue`.
    fn stream_off(&mut self, queue: CedrusV4l2Queue) -> Result<(), CedrusV4l2Error>;
    /// Map the driver buffer into the encoder's address space.
    fn mmap(&mut self, buffer: CedrusV4l2Buffer) -> Result<(), CedrusV4l2Error>;
    /// Unmap a previously mapped buffer.
    fn munmap(&mut self, buffer: CedrusV4l2Buffer) -> Result<(), CedrusV4l2Error>;
    /// Non-blocking poll of `queue`.
    fn poll(&mut self, queue: CedrusV4l2Queue) -> Result<CedrusV4l2PollEvent, CedrusV4l2Error>;
    /// Close the device fds. Called exactly once by the owning stream.
    fn close(&mut self) -> Result<(), CedrusV4l2Error>;
}

/// Owns the streamed-on queues and mapped buffers of one Cedrus V4L2 encoder
/// session and releases them exactly once.
///
/// Teardown (explicit [`shutdown`](Self::shutdown) or `Drop`) always issues
/// STREAMOFF for both queues in the fixed order output then capture, munmaps
/// every mapped buffer in reverse mapping order, and closes the device once.
/// Every step runs even when an earlier one fails: `shutdown` returns the first
/// error and `Drop` logs it. This is the only owner of the device handle, so
/// teardown never races another owner.
///
/// # Send
///
/// This type is `Send` because every field is `Send`: the device handle is
/// `Box<dyn CedrusV4l2Device + Send>` and the bookkeeping is plain data. The
/// V4L2 fds live inside the device handle, are not thread-affine, and all
/// access goes through `&mut self`, so moving the whole session to another
/// thread is sound. It is deliberately neither `Sync` nor `Clone`: one owner,
/// one teardown.
pub struct CedrusV4l2Stream {
    device: Box<dyn CedrusV4l2Device + Send>,
    mapped: Vec<CedrusV4l2Buffer>,
    closed: bool,
}

impl CedrusV4l2Stream {
    pub fn new(device: Box<dyn CedrusV4l2Device + Send>) -> Self {
        Self {
            device,
            mapped: Vec::new(),
            closed: false,
        }
    }

    /// Start streaming on `queue`.
    pub fn stream_on(&mut self, queue: CedrusV4l2Queue) -> Result<(), CedrusV4l2Error> {
        self.device.stream_on(queue)
    }

    /// Map `buffer` and remember it for teardown.
    pub fn map(&mut self, buffer: CedrusV4l2Buffer) -> Result<(), CedrusV4l2Error> {
        self.device.mmap(buffer)?;
        self.mapped.push(buffer);
        Ok(())
    }

    /// Poll `queue` with the default budget against the process clock.
    pub fn poll(&mut self, queue: CedrusV4l2Queue, budget: CedrusV4l2PollBudget) -> Result<(), CedrusV4l2Error> {
        let started = std::time::Instant::now();
        self.poll_with_clock(queue, budget, || started.elapsed().as_millis() as u64)
    }

    /// Poll `queue` with the default budget against an injected clock.
    pub fn poll_with_clock(
        &mut self,
        queue: CedrusV4l2Queue,
        budget: CedrusV4l2PollBudget,
        now_ms: impl FnMut() -> u64,
    ) -> Result<(), CedrusV4l2Error> {
        poll_bounded_with_clock(budget, || self.device.poll(queue), now_ms)
    }

    /// Whether teardown has completed.
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Stop both queues, unmap every mapped buffer and close the device.
    ///
    /// Idempotent: after the first call (successful or not) `Drop` does not
    /// touch the device again, so a failed close is never retried into a
    /// double close. Returns the first error while still attempting every step.
    pub fn shutdown(&mut self) -> Result<(), CedrusV4l2Error> {
        if self.closed {
            return Ok(());
        }
        let mut first_error = None;
        for queue in CedrusV4l2Queue::ALL {
            if let Err(err) = self.device.stream_off(queue) {
                warn!("Cedrus V4L2 STREAMOFF {} failed ({err}); continuing teardown", queue.as_str());
                first_error.get_or_insert(err);
            }
        }
        while let Some(buffer) = self.mapped.pop() {
            if let Err(err) = self.device.munmap(buffer) {
                warn!(
                    "Cedrus V4L2 munmap {}:{} failed ({err}); continuing teardown",
                    buffer.queue.as_str(),
                    buffer.index
                );
                first_error.get_or_insert(err);
            }
        }
        if let Err(err) = self.device.close() {
            warn!("Cedrus V4L2 device close failed ({err})");
            first_error.get_or_insert(err);
        }
        self.closed = true;
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for CedrusV4l2Stream {
    fn drop(&mut self) {
        if let Err(err) = self.shutdown() {
            warn!("Cedrus V4L2 teardown reported an error ({err})");
        }
    }
}

/// Probe-aware backend availability: the compiled CPU backends plus
/// `cedrus-v4l2` when `cedrus_probe` reports a usable device.
///
/// The Cedrus backend is appended after the CPU backends so `Auto` keeps its
/// existing CPU-first preference; an explicit `CedrusV4l2` request still tries
/// the device first. A probe failure leaves only the CPU backends.
pub fn available_h264_encoder_backends_with_probe(cedrus_probe: Option<&mut dyn CedrusV4l2Probe>) -> Vec<H264EncoderBackend> {
    let mut available = available_h264_encoder_backends().to_vec();
    if let Some(probe) = cedrus_probe {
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
                    .driver_caps(width, height)
                    .and_then(|caps| negotiate_cedrus_v4l2_contract(width, height, &caps))
                    .and_then(|contract| probe.create_encoder(&contract, fps))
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

/// A dashboard encoder that fences a hardware backend behind CPU fallback.
///
/// The wrapped encoder starts as whatever the selection factory constructed.
/// When the effective backend is `cedrus-v4l2` and a frame operation fails with
/// a [`CedrusV4l2Error`], the hardware encoder is dropped first (its teardown
/// issues STREAMOFF for both queues, unmaps its buffers and closes the device),
/// a CPU encoder is built, the stream generation is bumped and the effective
/// backend is updated *before* the operation is retried. Callers read
/// [`effective_backend`](Self::effective_backend) to refresh their keyframe
/// cache key before the next cache lookup and
/// [`stream_generation`](Self::stream_generation) to tell the new stream from
/// the failed one.
///
/// Partial output from the failed hardware attempt is truncated before the CPU
/// retry, so a returned packet never mixes the two streams.
pub struct FencedH264Encoder {
    width: i32,
    height: i32,
    fps: i32,
    encoder: Option<DashboardH264Encoder>,
    effective_backend: H264EncoderBackend,
    stream_generation: u64,
}

impl FencedH264Encoder {
    /// Wrap the encoder selection for `requested` (no device probe).
    pub fn new(width: i32, height: i32, fps: i32, requested: H264EncoderBackend) -> Result<Self, H264FrameBufferError> {
        let (encoder, effective_backend) = create_dashboard_h264_encoder(width, height, fps, requested)?;
        Ok(Self {
            width,
            height,
            fps,
            encoder: Some(encoder),
            effective_backend,
            stream_generation: 0,
        })
    }

    /// Wrap the probe-aware encoder selection for `requested`.
    pub fn with_probe(
        width: i32,
        height: i32,
        fps: i32,
        requested: H264EncoderBackend,
        cedrus_probe: Option<&mut dyn CedrusV4l2Probe>,
    ) -> Result<Self, H264FrameBufferError> {
        let (encoder, effective_backend) = create_dashboard_h264_encoder_with_probe(width, height, fps, requested, cedrus_probe)?;
        Ok(Self {
            width,
            height,
            fps,
            encoder: Some(encoder),
            effective_backend,
            stream_generation: 0,
        })
    }

    /// Backend currently producing frames. It changes to the CPU backend as
    /// soon as a hardware failure is fenced off.
    pub const fn effective_backend(&self) -> H264EncoderBackend {
        self.effective_backend
    }

    /// Monotonic stream generation, bumped whenever the hardware stream is
    /// dropped and rebuilt on the CPU.
    pub const fn stream_generation(&self) -> u64 {
        self.stream_generation
    }

    fn is_hardware_failure(&self, err: &H264FrameBufferError) -> bool {
        self.effective_backend == H264EncoderBackend::CedrusV4l2 && matches!(err, H264FrameBufferError::CedrusV4l2(_))
    }

    /// Drop the hardware encoder (running its teardown), build the CPU encoder
    /// and publish the new effective backend and stream generation.
    fn fail_over_to_cpu(&mut self) -> Result<(), H264FrameBufferError> {
        // Teardown first: the old stream is fully stopped (STREAMOFF both
        // queues, munmap, close) before a new CPU stream exists.
        drop(self.encoder.take());
        let (encoder, effective_backend) = create_dashboard_h264_encoder(self.width, self.height, self.fps, H264EncoderBackend::Auto)?;
        debug_assert_ne!(
            effective_backend,
            H264EncoderBackend::CedrusV4l2,
            "a fenced-off hardware backend must not be rebuilt"
        );
        self.encoder = Some(encoder);
        self.effective_backend = effective_backend;
        self.stream_generation = self.stream_generation.saturating_add(1);
        Ok(())
    }

    fn run_fenced(
        &mut self,
        out: &mut BytesMut,
        mut op: impl FnMut(&mut DashboardH264Encoder, &mut BytesMut) -> Result<(), H264FrameBufferError>,
    ) -> Result<(), H264FrameBufferError> {
        let start = out.len();
        if self.encoder.is_none() {
            // An earlier failover could not build the CPU encoder; retry it
            // before the next operation instead of using a missing encoder.
            out.truncate(start);
            self.fail_over_to_cpu()?;
        }
        let result = op(
            self.encoder
                .as_mut()
                .expect("encoder present after failover check"),
            out,
        );
        match result {
            Ok(()) => Ok(()),
            Err(err) if self.is_hardware_failure(&err) => {
                warn!("Cedrus V4L2 H264 encoder failed ({err}); dropping hardware and switching to CPU");
                out.truncate(start);
                self.fail_over_to_cpu()?;
                op(
                    self.encoder
                        .as_mut()
                        .expect("CPU encoder built by failover"),
                    out,
                )
            }
            Err(err) => Err(err),
        }
    }
}

impl H264Encoder for FencedH264Encoder {
    fn update_rgba(&mut self, rgba: &[u8], out: &mut BytesMut) -> Result<(), H264FrameBufferError> {
        self.run_fenced(out, |encoder, out| encoder.update_rgba(rgba, out))
    }

    fn get_headers(&mut self, out: &mut BytesMut) -> Result<(), H264FrameBufferError> {
        self.run_fenced(out, |encoder, out| encoder.get_headers(out))
    }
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

    /// Default driver report for a 320x240 RGBA stream that satisfies the
    /// dashboard contract.
    fn dashboard_caps() -> CedrusV4l2DriverCaps {
        CedrusV4l2DriverCaps {
            output_format: CedrusV4l2Format {
                pixel_format: CedrusV4l2PixelFormat::Rgba32,
                width: 320,
                height: 240,
                bytesperline: 1280,
                sizeimage: 1280 * 240,
            },
            controls: vec![
                CedrusV4l2Control::GopSize,
                CedrusV4l2Control::ForceKeyFrame,
                CedrusV4l2Control::SingleSlice,
                CedrusV4l2Control::DisableFrameSkip,
            ],
        }
    }

    /// Host-testable fake for the Cedrus device boundary: no device, no
    /// ioctl, just scripted probe/format/construct outcomes.
    struct FakeCedrusProbe {
        probe_error: Option<CedrusV4l2Error>,
        caps: Result<CedrusV4l2DriverCaps, CedrusV4l2Error>,
        create_error: Option<CedrusV4l2Error>,
        probe_calls: usize,
        caps_calls: usize,
        create_calls: usize,
        contract: Option<CedrusV4l2Contract>,
        /// When set, `create_encoder` returns a device-backed encoder that owns
        /// a real [`CedrusV4l2Stream`] over this fake device and fails its
        /// first operation.
        device_fixture: Option<FakeCedrusDevice>,
    }

    impl FakeCedrusProbe {
        fn available() -> Self {
            Self {
                probe_error: None,
                caps: Ok(dashboard_caps()),
                create_error: None,
                probe_calls: 0,
                caps_calls: 0,
                create_calls: 0,
                contract: None,
                device_fixture: None,
            }
        }

        fn probe_fails() -> Self {
            Self {
                probe_error: Some(CedrusV4l2Error::Probe("no cedrus device (fixture)")),
                ..Self::available()
            }
        }

        fn caps_fail() -> Self {
            Self {
                caps: Err(CedrusV4l2Error::Probe("ENOTTY querying controls (fixture)")),
                ..Self::available()
            }
        }

        fn construct_fails() -> Self {
            Self {
                create_error: Some(CedrusV4l2Error::Construct("streamon failed (fixture)")),
                ..Self::available()
            }
        }

        /// A driver that supports neither GOP_SIZE nor FORCE_KEY_FRAME.
        fn unsupported_contract() -> Self {
            Self {
                caps: Ok(CedrusV4l2DriverCaps {
                    controls: vec![CedrusV4l2Control::SingleSlice, CedrusV4l2Control::DisableFrameSkip],
                    ..dashboard_caps()
                }),
                ..Self::available()
            }
        }

        /// A driver reporting an unaligned RGBA stride and a short sizeimage.
        fn unaligned_stride() -> Self {
            Self {
                caps: Ok(CedrusV4l2DriverCaps {
                    output_format: CedrusV4l2Format {
                        bytesperline: 1300,
                        sizeimage: 100,
                        ..dashboard_caps().output_format
                    },
                    ..dashboard_caps()
                }),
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

        fn driver_caps(&mut self, _width: i32, _height: i32) -> Result<CedrusV4l2DriverCaps, CedrusV4l2Error> {
            self.caps_calls += 1;
            self.caps.clone()
        }

        fn create_encoder(&mut self, contract: &CedrusV4l2Contract, fps: i32) -> Result<DashboardH264Encoder, CedrusV4l2Error> {
            self.create_calls += 1;
            match &self.create_error {
                Some(err) => Err(err.clone()),
                None => {
                    self.contract = Some(contract.clone());
                    match &self.device_fixture {
                        Some(device) => Ok(Box::new(FailingCedrusEncoder::new(device.clone()))),
                        None => Ok(Box::new(MockH264Encoder::new(
                            contract.output_format.width as i32,
                            contract.output_format.height as i32,
                            fps,
                        ))),
                    }
                }
            }
        }
    }

    /// Scripted driver state shared between the fake device and the test, so a
    /// test can inspect the teardown log after the owning stream is dropped.
    /// `Arc<Mutex<_>>` (not `Rc<RefCell<_>>`) keeps the fake `Send`, matching
    /// the real device-handle requirement.
    #[derive(Debug, Default)]
    struct FakeDeviceState {
        log: Vec<String>,
        stream_off_failures: Vec<CedrusV4l2Queue>,
    }

    #[derive(Clone, Default)]
    struct FakeCedrusDevice {
        state: std::sync::Arc<std::sync::Mutex<FakeDeviceState>>,
    }

    impl FakeCedrusDevice {
        fn new() -> Self {
            Self::default()
        }

        fn log(&self) -> Vec<String> {
            self.state.lock().unwrap().log.clone()
        }

        fn fail_stream_off(&self, queue: CedrusV4l2Queue) {
            self.state.lock().unwrap().stream_off_failures.push(queue);
        }
    }

    impl CedrusV4l2Device for FakeCedrusDevice {
        fn stream_on(&mut self, queue: CedrusV4l2Queue) -> Result<(), CedrusV4l2Error> {
            self.state
                .lock()
                .unwrap()
                .log
                .push(format!("stream_on:{}", queue.as_str()));
            Ok(())
        }

        fn stream_off(&mut self, queue: CedrusV4l2Queue) -> Result<(), CedrusV4l2Error> {
            let mut state = self.state.lock().unwrap();
            state.log.push(format!("stream_off:{}", queue.as_str()));
            if state.stream_off_failures.contains(&queue) {
                Err(CedrusV4l2Error::Device("STREAMOFF failed (fixture)"))
            } else {
                Ok(())
            }
        }

        fn mmap(&mut self, buffer: CedrusV4l2Buffer) -> Result<(), CedrusV4l2Error> {
            self.state
                .lock()
                .unwrap()
                .log
                .push(format!("mmap:{}:{}", buffer.queue.as_str(), buffer.index));
            Ok(())
        }

        fn munmap(&mut self, buffer: CedrusV4l2Buffer) -> Result<(), CedrusV4l2Error> {
            self.state
                .lock()
                .unwrap()
                .log
                .push(format!("munmap:{}:{}", buffer.queue.as_str(), buffer.index));
            Ok(())
        }

        fn poll(&mut self, queue: CedrusV4l2Queue) -> Result<CedrusV4l2PollEvent, CedrusV4l2Error> {
            self.state
                .lock()
                .unwrap()
                .log
                .push(format!("poll:{}", queue.as_str()));
            Ok(CedrusV4l2PollEvent::Pending)
        }

        fn close(&mut self) -> Result<(), CedrusV4l2Error> {
            self.state.lock().unwrap().log.push("close".to_string());
            Ok(())
        }
    }

    /// Device-backed encoder fixture that owns a real [`CedrusV4l2Stream`] and
    /// fails its first operation after appending partial bytes, like a driver
    /// error mid-packet. Dropping it runs the stream teardown.
    struct FailingCedrusEncoder {
        _stream: CedrusV4l2Stream,
        fail_update: bool,
        fail_headers: bool,
    }

    impl FailingCedrusEncoder {
        /// Marker the test asserts is absent from the fenced output.
        const PARTIAL: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];

        fn new(device: FakeCedrusDevice) -> Self {
            let mut stream = CedrusV4l2Stream::new(Box::new(device));
            stream.stream_on(CedrusV4l2Queue::Output).unwrap();
            stream.stream_on(CedrusV4l2Queue::Capture).unwrap();
            stream
                .map(CedrusV4l2Buffer::new(CedrusV4l2Queue::Output, 0))
                .unwrap();
            stream
                .map(CedrusV4l2Buffer::new(CedrusV4l2Queue::Capture, 1))
                .unwrap();
            Self {
                _stream: stream,
                fail_update: true,
                fail_headers: true,
            }
        }
    }

    impl H264Encoder for FailingCedrusEncoder {
        fn update_rgba(&mut self, _rgba: &[u8], out: &mut BytesMut) -> Result<(), H264FrameBufferError> {
            out.extend_from_slice(&Self::PARTIAL);
            if self.fail_update {
                return Err(H264FrameBufferError::CedrusV4l2(CedrusV4l2Error::Device("DQBUF failed (fixture)")));
            }
            Ok(())
        }

        fn get_headers(&mut self, out: &mut BytesMut) -> Result<(), H264FrameBufferError> {
            out.extend_from_slice(&[0, 0, 0, 1, 0x67]);
            out.extend_from_slice(&Self::PARTIAL);
            if self.fail_headers {
                return Err(H264FrameBufferError::CedrusV4l2(CedrusV4l2Error::PollTimeout {
                    attempts: 3,
                    timeout_ms: 10,
                }));
            }
            Ok(())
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
        assert_eq!(probe.caps_calls, 1);
        assert_eq!(probe.create_calls, 1);
        let contract = probe
            .contract
            .as_ref()
            .expect("the device encoder is built from a negotiated contract");
        assert_eq!(contract.keyframe, CedrusV4l2KeyframeControl::GopSize);
        assert_eq!(contract.slices_per_frame, 1);
        assert!(!contract.frame_skip);
        assert_eq!(contract.output_format.bytesperline, 1280);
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
        assert_eq!(probe.caps_calls, 0, "a failed probe must not query driver caps");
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
        assert_eq!(probe.caps_calls, 1);
        assert_eq!(probe.create_calls, 1, "the probed device is tried before falling back");
        assert_dashboard_encoder_contract(&mut encoder);
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn cedrus_driver_caps_failure_falls_back_to_cpu_encoder_and_backend() {
        let mut probe = FakeCedrusProbe::caps_fail();
        let (mut encoder, effective) =
            create_dashboard_h264_encoder_with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();

        assert!(
            matches!(effective, H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "caps failure must report a CPU effective backend, got {effective:?}"
        );
        assert_eq!(probe.caps_calls, 1);
        assert_eq!(probe.create_calls, 0, "no contract means no device encoder construction");
        assert_dashboard_encoder_contract(&mut encoder);
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn cedrus_unsupported_contract_falls_back_to_cpu_encoder_and_backend() {
        let mut probe = FakeCedrusProbe::unsupported_contract();
        let (mut encoder, effective) =
            create_dashboard_h264_encoder_with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();

        assert!(
            matches!(effective, H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "an unsupported contract must report a CPU effective backend, got {effective:?}"
        );
        assert_eq!(probe.caps_calls, 1);
        assert_eq!(
            probe.create_calls, 0,
            "an unsupported contract must not construct the device encoder"
        );
        assert!(probe.contract.is_none());
        assert_dashboard_encoder_contract(&mut encoder);
    }

    #[test]
    fn cedrus_unaligned_driver_stride_is_negotiated_up() {
        let mut probe = FakeCedrusProbe::unaligned_stride();
        let (_encoder, effective) =
            create_dashboard_h264_encoder_with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();

        assert_eq!(effective, H264EncoderBackend::CedrusV4l2);
        let contract = probe
            .contract
            .expect("a valid contract constructs the device encoder");
        assert_eq!(contract.output_format.bytesperline, 1344, "RGBA rows are 64-byte aligned");
        assert_eq!(contract.output_format.sizeimage, 1344 * 240);
    }

    #[test]
    fn contract_prefers_gop_size_for_one_idr_per_input() {
        let contract = negotiate_cedrus_v4l2_contract(320, 240, &dashboard_caps()).unwrap();
        assert_eq!(contract.keyframe, CedrusV4l2KeyframeControl::GopSize);
        assert!(!contract.forces_key_frame_per_frame());
        assert_eq!(
            contract.controls(),
            vec![
                CedrusV4l2ControlValue::GopSize(1),
                CedrusV4l2ControlValue::SlicesPerFrame(1),
                CedrusV4l2ControlValue::FrameSkip(false),
            ]
        );
    }

    #[test]
    fn contract_uses_force_key_frame_when_gop_size_is_missing() {
        let caps = CedrusV4l2DriverCaps {
            controls: vec![
                CedrusV4l2Control::ForceKeyFrame,
                CedrusV4l2Control::SingleSlice,
                CedrusV4l2Control::DisableFrameSkip,
            ],
            ..dashboard_caps()
        };
        let contract = negotiate_cedrus_v4l2_contract(320, 240, &caps).unwrap();
        assert_eq!(contract.keyframe, CedrusV4l2KeyframeControl::ForceKeyFrame);
        assert!(contract.forces_key_frame_per_frame());
        assert_eq!(contract.controls()[0], CedrusV4l2ControlValue::ForceKeyFrame);
    }

    #[test]
    fn contract_pins_single_slice_and_disables_frame_skip() {
        let contract = negotiate_cedrus_v4l2_contract(320, 240, &dashboard_caps()).unwrap();
        assert_eq!(contract.slices_per_frame, 1);
        assert!(!contract.frame_skip);
    }

    #[test]
    fn contract_fails_closed_without_any_keyframe_control() {
        let caps = CedrusV4l2DriverCaps {
            controls: vec![CedrusV4l2Control::SingleSlice, CedrusV4l2Control::DisableFrameSkip],
            ..dashboard_caps()
        };
        assert_eq!(
            negotiate_cedrus_v4l2_contract(320, 240, &caps),
            Err(CedrusV4l2Error::UnsupportedContract(
                "driver supports neither GOP_SIZE=1 nor FORCE_KEY_FRAME"
            ))
        );
    }

    #[test]
    fn contract_fails_closed_without_single_slice() {
        let caps = CedrusV4l2DriverCaps {
            controls: vec![CedrusV4l2Control::GopSize, CedrusV4l2Control::DisableFrameSkip],
            ..dashboard_caps()
        };
        assert!(matches!(
            negotiate_cedrus_v4l2_contract(320, 240, &caps),
            Err(CedrusV4l2Error::UnsupportedContract(_))
        ));
    }

    #[test]
    fn contract_fails_closed_without_frame_skip_disable() {
        let caps = CedrusV4l2DriverCaps {
            controls: vec![CedrusV4l2Control::GopSize, CedrusV4l2Control::SingleSlice],
            ..dashboard_caps()
        };
        assert!(matches!(
            negotiate_cedrus_v4l2_contract(320, 240, &caps),
            Err(CedrusV4l2Error::UnsupportedContract(_))
        ));
    }

    #[test]
    fn contract_fails_closed_for_non_positive_dimensions() {
        for (width, height) in [(0, 240), (320, 0), (-1, 240), (320, -1)] {
            assert!(matches!(
                negotiate_cedrus_v4l2_contract(width, height, &dashboard_caps()),
                Err(CedrusV4l2Error::UnsupportedContract(_))
            ));
        }
    }

    #[test]
    fn pixel_format_alignment_matches_dashboard_requirements() {
        assert_eq!(CedrusV4l2PixelFormat::Rgba32.as_str(), "rgba32");
        assert_eq!(CedrusV4l2PixelFormat::Nv12.as_str(), "nv12");
        assert_eq!(CedrusV4l2PixelFormat::Rgba32.bytesperline_alignment(), 64);
        assert_eq!(CedrusV4l2PixelFormat::Nv12.bytesperline_alignment(), 16);
    }

    fn rgba_format(bytesperline: u32, sizeimage: u32) -> CedrusV4l2Format {
        CedrusV4l2Format {
            pixel_format: CedrusV4l2PixelFormat::Rgba32,
            width: 320,
            height: 240,
            bytesperline,
            sizeimage,
        }
    }

    #[test]
    fn aligned_driver_format_is_honored_exactly() {
        let driver = rgba_format(1280, 1280 * 240);
        assert_eq!(driver.negotiated(320, 240).unwrap(), driver);
    }

    #[test]
    fn unaligned_rgba_stride_and_short_sizeimage_are_adjusted() {
        let format = rgba_format(1300, 100).negotiated(320, 240).unwrap();
        assert_eq!(format.bytesperline, 1344, "RGBA rows require 64-byte alignment");
        assert_eq!(format.sizeimage, 1344 * 240);
    }

    #[test]
    fn rgba_stride_below_one_pixel_row_is_raised() {
        let format = rgba_format(16, 16).negotiated(320, 240).unwrap();
        assert_eq!(format.bytesperline, 1280);
        assert_eq!(format.sizeimage, 1280 * 240);
    }

    #[test]
    fn nv12_uses_16_byte_alignment_and_luma_plus_chroma_size() {
        let driver = CedrusV4l2Format {
            pixel_format: CedrusV4l2PixelFormat::Nv12,
            width: 320,
            height: 240,
            bytesperline: 322,
            sizeimage: 1,
        };
        let format = driver.negotiated(320, 240).unwrap();
        assert_eq!(format.bytesperline, 336);
        assert_eq!(format.sizeimage, 336 * 240 + 336 * 120);

        let aligned = CedrusV4l2Format {
            bytesperline: 320,
            sizeimage: 320 * 240 * 3 / 2,
            ..driver
        };
        assert_eq!(aligned.negotiated(320, 240).unwrap(), aligned);
    }

    #[test]
    fn larger_driver_sizeimage_is_honored() {
        let format = rgba_format(1280, 400_000).negotiated(320, 240).unwrap();
        assert_eq!(format.sizeimage, 400_000);
    }

    #[test]
    fn format_fails_closed_on_invalid_driver_report() {
        assert!(matches!(
            rgba_format(1280, 307_200).negotiated(0, 240),
            Err(CedrusV4l2Error::InvalidFormat(_))
        ));
        assert!(matches!(
            rgba_format(1280, 307_200).negotiated(640, 480),
            Err(CedrusV4l2Error::InvalidFormat(_))
        ));
        assert!(matches!(
            rgba_format(0, 307_200).negotiated(320, 240),
            Err(CedrusV4l2Error::InvalidFormat(_))
        ));
        assert!(matches!(
            rgba_format(1280, 0).negotiated(320, 240),
            Err(CedrusV4l2Error::InvalidFormat(_))
        ));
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

    #[test]
    fn stream_teardown_stops_both_queues_unmaps_buffers_and_closes_once() {
        let device = FakeCedrusDevice::new();
        let mut stream = CedrusV4l2Stream::new(Box::new(device.clone()));
        stream.stream_on(CedrusV4l2Queue::Output).unwrap();
        stream.stream_on(CedrusV4l2Queue::Capture).unwrap();
        stream
            .map(CedrusV4l2Buffer::new(CedrusV4l2Queue::Output, 0))
            .unwrap();
        stream
            .map(CedrusV4l2Buffer::new(CedrusV4l2Queue::Capture, 1))
            .unwrap();

        drop(stream);

        assert_eq!(
            device.log(),
            vec![
                "stream_on:output",
                "stream_on:capture",
                "mmap:output:0",
                "mmap:capture:1",
                // STREAMOFF both queues, output first...
                "stream_off:output",
                "stream_off:capture",
                // ...then buffers in reverse mapping order, then one close.
                "munmap:capture:1",
                "munmap:output:0",
                "close",
            ]
        );
    }

    #[test]
    fn stream_teardown_continues_after_errors_and_is_idempotent() {
        let device = FakeCedrusDevice::new();
        device.fail_stream_off(CedrusV4l2Queue::Output);
        let mut stream = CedrusV4l2Stream::new(Box::new(device.clone()));
        stream
            .map(CedrusV4l2Buffer::new(CedrusV4l2Queue::Capture, 0))
            .unwrap();

        let err = stream.shutdown().unwrap_err();
        assert!(matches!(err, CedrusV4l2Error::Device(_)));
        assert!(stream.is_closed());
        assert!(stream.shutdown().is_ok(), "a closed stream is a no-op");

        let log = device.log();
        assert_eq!(
            log.iter()
                .filter(|entry| entry.as_str() == "stream_off:output")
                .count(),
            1
        );
        assert_eq!(
            log.iter()
                .filter(|entry| entry.as_str() == "stream_off:capture")
                .count(),
            1,
            "a failed output STREAMOFF must not skip the capture queue"
        );
        assert_eq!(
            log.iter()
                .filter(|entry| entry.as_str() == "munmap:capture:0")
                .count(),
            1
        );
        assert_eq!(log.iter().filter(|entry| entry.as_str() == "close").count(), 1);

        drop(stream);
        assert_eq!(device.log(), log, "Drop must not retry a completed teardown");
    }

    #[test]
    fn bounded_poll_times_out_by_clock() {
        let mut now = 0u64;
        let mut polls = 0;
        let err = poll_bounded_with_clock(
            CedrusV4l2PollBudget::new(10, 100),
            || {
                polls += 1;
                Ok(CedrusV4l2PollEvent::Pending)
            },
            || {
                now += 4;
                now
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            CedrusV4l2Error::PollTimeout {
                attempts: 3,
                timeout_ms: 10
            }
        );
        assert_eq!(polls, 3);
    }

    #[test]
    fn bounded_poll_respects_attempt_cap_without_clock_progress() {
        let mut polls = 0;
        let err = poll_bounded_with_clock(
            CedrusV4l2PollBudget::new(1_000, 3),
            || {
                polls += 1;
                Ok(CedrusV4l2PollEvent::Pending)
            },
            || 0,
        )
        .unwrap_err();
        assert_eq!(
            err,
            CedrusV4l2Error::PollTimeout {
                attempts: 3,
                timeout_ms: 1_000
            }
        );
        assert_eq!(polls, 3, "the attempt cap bounds a poll loop even with a stalled clock");
    }

    #[test]
    fn bounded_poll_returns_ready_and_propagates_device_errors() {
        let mut events = vec![Ok(CedrusV4l2PollEvent::Pending), Ok(CedrusV4l2PollEvent::Ready)].into_iter();
        let mut now = 0;
        poll_bounded_with_clock(
            CedrusV4l2PollBudget::new(100, 10),
            || events.next().unwrap(),
            || {
                now += 1;
                now
            },
        )
        .unwrap();

        let mut calls = 0;
        let err = poll_bounded_with_clock(
            CedrusV4l2PollBudget::new(100, 10),
            || {
                calls += 1;
                Err(CedrusV4l2Error::Device("POLLERR (fixture)"))
            },
            || 0,
        )
        .unwrap_err();
        assert_eq!(err, CedrusV4l2Error::Device("POLLERR (fixture)"));
        assert_eq!(calls, 1, "device errors are not retried");
    }

    #[test]
    fn stream_poll_is_bounded_by_the_budget() {
        let device = FakeCedrusDevice::new();
        let mut stream = CedrusV4l2Stream::new(Box::new(device.clone()));
        let mut now = 0u64;
        let err = stream
            .poll_with_clock(CedrusV4l2Queue::Capture, CedrusV4l2PollBudget::new(6, 10), || {
                now += 2;
                now
            })
            .unwrap_err();
        assert!(matches!(err, CedrusV4l2Error::PollTimeout { .. }));
        assert_eq!(device.log(), vec!["poll:capture", "poll:capture", "poll:capture"]);
    }

    #[test]
    fn lifecycle_owners_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<CedrusV4l2Stream>();
        assert_send::<FencedH264Encoder>();
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn hardware_failure_fails_over_to_cpu_and_tears_down_before_next_lookup() {
        let device = FakeCedrusDevice::new();
        let mut probe = FakeCedrusProbe::available();
        probe.device_fixture = Some(device.clone());

        let mut fenced = FencedH264Encoder::with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();
        assert_eq!(fenced.effective_backend(), H264EncoderBackend::CedrusV4l2);
        assert_eq!(fenced.stream_generation(), 0);

        let mut out = BytesMut::new();
        fenced
            .update_rgba(&vec![0x42; 320 * 240 * 4], &mut out)
            .unwrap();

        assert!(
            matches!(fenced.effective_backend(), H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "a hardware failure must publish the CPU backend before the caller's next cache lookup"
        );
        assert_eq!(fenced.stream_generation(), 1, "the CPU stream is a new generation");
        assert!(!out.is_empty());
        assert!(
            !out.windows(4)
                .any(|window| window == FailingCedrusEncoder::PARTIAL),
            "partial hardware output must be truncated before the CPU retry"
        );

        let log = device.log();
        assert!(log.contains(&"stream_off:output".to_string()));
        assert!(log.contains(&"stream_off:capture".to_string()));
        assert_eq!(
            log.iter()
                .filter(|entry| entry.as_str() == "munmap:output:0")
                .count(),
            1
        );
        assert_eq!(
            log.iter()
                .filter(|entry| entry.as_str() == "munmap:capture:1")
                .count(),
            1
        );
        assert_eq!(log.iter().filter(|entry| entry.as_str() == "close").count(), 1);

        // The CPU encoder keeps working and the hardware is never retried.
        let mut second = BytesMut::new();
        fenced
            .update_rgba(&vec![0x24; 320 * 240 * 4], &mut second)
            .unwrap();
        assert_eq!(fenced.stream_generation(), 1);
        assert_eq!(
            device
                .log()
                .iter()
                .filter(|entry| entry.as_str() == "close")
                .count(),
            1
        );
    }

    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn header_failure_also_fences_to_cpu() {
        let device = FakeCedrusDevice::new();
        let mut probe = FakeCedrusProbe::available();
        probe.device_fixture = Some(device.clone());
        let mut fenced = FencedH264Encoder::with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();

        let mut headers = BytesMut::new();
        fenced.get_headers(&mut headers).unwrap();
        assert_eq!(annexb_nal_types(&headers), vec![7, 8], "only CPU SPS/PPS are returned");
        assert!(matches!(
            fenced.effective_backend(),
            H264EncoderBackend::X264 | H264EncoderBackend::OpenH264
        ));
        assert_eq!(fenced.stream_generation(), 1);
        assert_eq!(
            device
                .log()
                .iter()
                .filter(|entry| entry.as_str() == "close")
                .count(),
            1
        );
    }

    #[test]
    fn cpu_encoder_failure_is_not_fenced() {
        let mut fenced = FencedH264Encoder {
            width: 320,
            height: 240,
            fps: 30,
            encoder: Some(Box::new(MockH264Encoder::failing(320, 240, 30))),
            effective_backend: H264EncoderBackend::X264,
            stream_generation: 7,
        };
        let mut out = BytesMut::new();
        assert!(matches!(
            fenced.update_rgba(&vec![0u8; 320 * 240 * 4], &mut out),
            Err(H264FrameBufferError::MockEncoder(_))
        ));
        assert_eq!(fenced.effective_backend(), H264EncoderBackend::X264);
        assert_eq!(fenced.stream_generation(), 7, "a CPU failure must not bump the stream generation");
    }

    fn solid_rgba(width: usize, height: usize, rgb: [u8; 3]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(width * height * 4);
        for _ in 0..width * height {
            frame.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 0xff]);
        }
        frame
    }

    fn mean_rgba(rgba: &[u8]) -> (f64, f64, f64) {
        let pixel_count = rgba.len() / 4;
        let mut sums = [0f64; 3];
        for pixel in rgba.chunks_exact(4) {
            for (sum, channel) in sums.iter_mut().zip(pixel) {
                *sum += f64::from(*channel);
            }
        }
        (
            sums[0] / pixel_count as f64,
            sums[1] / pixel_count as f64,
            sums[2] / pixel_count as f64,
        )
    }

    fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    /// Fresh-decoder interop for the real CPU fallback encoder: every frame is
    /// a matching SPS/PPS + single IDR packet that a brand new software decoder
    /// decodes on its own (no predecessor), with the decoded content following
    /// the input. This is the deterministic offline stand-in for the dashboard
    /// decoder; it makes no hardware claim.
    #[test]
    #[cfg(feature = "x264")]
    fn cpu_fallback_output_decodes_in_a_fresh_decoder_per_frame() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (320usize, 240usize);
        let (mut encoder, effective) =
            create_dashboard_h264_encoder(width as i32, height as i32, 30, H264EncoderBackend::FutureHardware).unwrap();
        assert!(
            matches!(effective, H264EncoderBackend::X264 | H264EncoderBackend::OpenH264),
            "the offline fallback must construct a compiled CPU backend, got {effective:?}"
        );

        let solid = |rgb: [u8; 3]| solid_rgba(width, height, rgb);
        let mut split = solid_rgba(width, height, [255, 255, 255]);
        for pixel in split[(height / 2) * width * 4..].chunks_exact_mut(4) {
            pixel[..3].copy_from_slice(&[0, 0, 0]);
        }
        // (name, input frame, mean RGBA channel ranges)
        let cases: [(&str, Vec<u8>, [(f64, f64); 3]); 4] = [
            ("solid red", solid([255, 0, 0]), [(200.0, 256.0), (0.0, 60.0), (0.0, 60.0)]),
            ("solid green", solid([0, 255, 0]), [(0.0, 60.0), (200.0, 256.0), (0.0, 60.0)]),
            ("solid blue", solid([0, 0, 255]), [(0.0, 60.0), (0.0, 60.0), (200.0, 256.0)]),
            ("top white / bottom black", split, [(120.0, 135.0); 3]),
        ];

        for (name, mut source, expected_means) in cases {
            let mut headers = BytesMut::new();
            encoder.get_headers(&mut headers).unwrap();
            assert_eq!(annexb_nal_types(&headers), vec![7, 8], "{name}: matching SPS/PPS");

            let mut frame = BytesMut::new();
            encoder.update_rgba(&source, &mut frame).unwrap();
            assert_eq!(annexb_nal_types(&frame), vec![5], "{name}: exactly one IDR slice");

            let mut packet = headers.to_vec();
            packet.extend_from_slice(&frame);
            assert_eq!(annexb_nal_types(&packet), vec![7, 8, 5], "{name}: valid IDR ordering");

            // The same packet through the shipped pure parser/demux seam: SPS,
            // PPS and exactly one IDR, in that order, with no parameter set
            // after the frame.
            let parsed = crate::split_annexb_nals(&packet).unwrap();
            assert_eq!(
                parsed.iter().map(|nal| nal.nal_type()).collect::<Vec<_>>(),
                vec![7, 8, 5],
                "{name}: parser sees SPS, PPS then one IDR"
            );
            let demuxed = crate::demux_annexb_packet(&packet).unwrap();
            assert_eq!(
                demuxed
                    .headers()
                    .iter()
                    .map(|nal| nal.nal_type())
                    .collect::<Vec<_>>(),
                vec![7, 8],
                "{name}: demux keeps only SPS/PPS as headers"
            );
            assert_eq!(demuxed.frame().nal_type(), 5, "{name}: demux keeps only the IDR as the frame");

            assert!(!contains_subslice(&frame, &headers), "{name}: SPS/PPS leaked into the frame");
            assert!(!contains_subslice(&headers, &frame), "{name}: the IDR leaked into the headers");

            // The packet was produced at encode time: replacing the source
            // buffer afterwards must not change what the decoder sees.
            source.fill(0);

            let mut decoder = Decoder::new().unwrap();
            let decoded = decoder
                .decode(&packet)
                .unwrap()
                .unwrap_or_else(|| panic!("{name}: a complete IDR must decode without a predecessor"));
            assert_eq!(decoded.dimensions(), (width, height), "{name}: decoded geometry");

            let mut rgba = vec![0u8; width * height * 4];
            decoded.write_rgba8(&mut rgba);
            let means = mean_rgba(&rgba);
            let means = [means.0, means.1, means.2];
            for (channel, (mean, (min, max))) in means.into_iter().zip(expected_means).enumerate() {
                assert!(
                    mean >= min && mean <= max,
                    "{name}: channel mean {mean:.2} outside {min}..={max} (all means {means:?})"
                );
            }
        }
    }

    /// A hardware failure fences the encoder to the CPU backend and bumps the
    /// stream generation, so a keyframe cache entry written for the hardware
    /// stream (or another fps) is stale before the caller's next lookup.
    #[test]
    #[cfg(any(feature = "x264", feature = "openh264"))]
    fn hardware_failover_invalidates_stale_keyframe_cache_keys() {
        use crate::{KeyframeCacheEntry, KeyframeCacheFile, KeyframeCacheFileError, KeyframeCacheKey};

        let cache_path = std::env::temp_dir().join(format!(
            "catplay-fenced-keyframe-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache = KeyframeCacheFile::new(&cache_path);

        let device = FakeCedrusDevice::new();
        let mut probe = FakeCedrusProbe::available();
        probe.device_fixture = Some(device);
        let mut fenced = FencedH264Encoder::with_probe(320, 240, 30, H264EncoderBackend::CedrusV4l2, Some(&mut probe)).unwrap();
        assert_eq!(fenced.effective_backend(), H264EncoderBackend::CedrusV4l2);

        let entry = KeyframeCacheEntry {
            sps_pps: vec![0, 0, 0, 1, 0x67],
            keyframe: vec![0, 0, 0, 1, 0x65, 0x88],
        };
        let hardware_key = KeyframeCacheKey {
            hash: "dashboard".to_owned(),
            width: 320,
            height: 240,
            dpi: 160,
            encoder_config: keyframe_cache_encoder_config(fenced.effective_backend(), 30).unwrap(),
        };
        cache.store(&hardware_key, &entry).unwrap();

        // fps is part of the cache identity even while the backend is unchanged.
        let fps_changed = KeyframeCacheKey {
            encoder_config: keyframe_cache_encoder_config(fenced.effective_backend(), 60).unwrap(),
            ..hardware_key.clone()
        };
        assert_ne!(fps_changed, hardware_key);
        assert!(matches!(cache.load(&fps_changed), Err(KeyframeCacheFileError::OutOfDate)));

        // A hardware failure fences to CPU and starts a new stream generation...
        let mut out = BytesMut::new();
        fenced
            .update_rgba(&vec![0x42; 320 * 240 * 4], &mut out)
            .unwrap();
        assert!(matches!(
            fenced.effective_backend(),
            H264EncoderBackend::X264 | H264EncoderBackend::OpenH264
        ));
        assert_eq!(fenced.stream_generation(), 1);

        // ...so the hardware-era key is stale before the next cache lookup.
        let cpu_key = KeyframeCacheKey {
            encoder_config: keyframe_cache_encoder_config(fenced.effective_backend(), 30).unwrap(),
            ..hardware_key.clone()
        };
        assert_ne!(cpu_key, hardware_key);
        assert!(matches!(cache.load(&cpu_key), Err(KeyframeCacheFileError::OutOfDate)));
        assert_eq!(
            cache.load(&hardware_key).unwrap(),
            entry,
            "the stale entry is left untouched, just never reused"
        );

        let _ = std::fs::remove_file(&cache_path);
    }

    #[test]
    fn encoded_payload_is_independent_of_source_mutation() {
        let (width, height) = (32usize, 24usize);
        let mut encoder = MockH264Encoder::new(width as i32, height as i32, 30);
        let mut source = vec![0x11; width * height * 4];

        let mut out = BytesMut::new();
        encoder.update_rgba(&source, &mut out).unwrap();
        let encoded = out.to_vec();

        // The payload is computed at encode time: replacing the source buffer
        // afterwards changes neither the packet nor its length.
        source.fill(0x99);
        assert_eq!(out.to_vec(), encoded);

        // Encoding the replaced source yields a different packet, so the
        // output depends on the input at encode time, not on shared storage.
        let mut reencoded = BytesMut::new();
        encoder.update_rgba(&source, &mut reencoded).unwrap();
        assert_ne!(reencoded.to_vec(), encoded);
    }

    #[test]
    fn independent_payloads_share_no_state() {
        let (width, height) = (32usize, 24usize);
        let mut encoder = MockH264Encoder::new(width as i32, height as i32, 30);
        let frame = vec![0x5a; width * height * 4];

        let mut first = BytesMut::new();
        let mut second = BytesMut::new();
        encoder.update_rgba(&frame, &mut first).unwrap();
        encoder.update_rgba(&frame, &mut second).unwrap();
        assert_eq!(first, second);
        assert_ne!(first.as_ptr(), second.as_ptr(), "equal payloads are still separate buffers");

        first[5] ^= 0xff;
        assert_ne!(first, second, "mutating one payload must not touch the other");
    }

    #[test]
    fn headers_and_frame_payloads_do_not_leak_into_each_other() {
        let mut encoder = MockH264Encoder::new(320, 240, 30);
        let mut headers = BytesMut::new();
        encoder.get_headers(&mut headers).unwrap();
        let mut frame = BytesMut::new();
        encoder
            .update_rgba(&vec![0x42; 320 * 240 * 4], &mut frame)
            .unwrap();

        assert_eq!(annexb_nal_types(&headers), vec![7, 8]);
        assert_eq!(annexb_nal_types(&frame), vec![5]);
        assert!(!contains_subslice(&frame, &headers), "SPS/PPS must never be appended to the frame");
        assert!(
            !contains_subslice(&headers, &frame),
            "the IDR must never be appended to the headers"
        );
    }
}
