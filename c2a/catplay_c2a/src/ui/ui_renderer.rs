use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use bytes::BytesMut;
use catplay_cache::{KeyframeCacheEntry, KeyframeCacheFile, KeyframeCacheFileError, KeyframeCacheKey};
use catplay_carplay::video::{AvccConfig, AvccConfigExtended, EncodedVideoFrame, NalChunk, Pts};
use catplay_fb::split_screen::{SplitConfig, SplitLayout, SplitMode, WidgetId};
use catplay_fb::{
    AnnexBError, Canvas, DashboardH264Encoder, EncodeOptions, Frame, H264Encoder, H264EncoderBackend, H264FrameBufferError, RenderError,
    Renderer, RgbFormat, demux_annexb_packet, split_annexb_nals,
};
use catplay_raster::widget_strip::{WidgetKind, WidgetStripPager};
use catplay_tracing_macro::trace_time;
use log::{info, warn};

use crate::ui::{UiState, native_dashboard::theme::Theme};
use crate::widget_album_art::WidgetAlbumArtCache;
use crate::widget_cards::{WidgetCardContext, format_pager_page};
use crate::widget_strip_render::render_widget_strip_with_cache;

pub struct UiRenderer {
    width: i32,
    height: i32,
    fps: u32,
    dpi: f32,
    fb: Renderer,
    encoder_backend: H264EncoderBackend,
    headers: BytesMut,
    last_state: UiState,
    theme: Theme,
    persist_dir: Option<PathBuf>,
    /// Persistent render-session cache: unchanged widget album art decodes once.
    widget_album_art_cache: WidgetAlbumArtCache,
    /// Effective split-screen widget strip, when the split render path is active.
    split_widget_config: Option<SplitConfig>,
    /// Fingerprint of the live widget content last painted, for strip dirty checks.
    last_widget_fingerprint: Option<u64>,
}

#[derive(thiserror::Error, Debug)]
pub enum UiError {
    #[error("H264 error: {0}")]
    H264(#[from] H264FrameBufferError),
    #[error("Rendering error: {0}")]
    Render(#[from] RenderError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Annex-B error: {0}")]
    AnnexB(#[from] AnnexBError),
}

pub type UiResult<T> = Result<T, UiError>;

impl UiRenderer {
    pub fn new(width: i32, height: i32, fps: u32, dpi: f32, persist_dir: Option<PathBuf>) -> UiResult<Self> {
        // Pre-resolve the effective backend so keyframe-cache lookups made
        // before the first encode use the same backend name that a
        // successful `Auto` encode will report.
        let encoder_backend =
            catplay_fb::resolve_h264_encoder_backend(H264EncoderBackend::Auto, catplay_fb::available_h264_encoder_backends())
                .unwrap_or_else(H264EncoderBackend::preferred_backend);
        Ok(Self {
            width,
            height,
            fps,
            dpi,
            fb: Renderer::new(width, height, dpi),
            encoder_backend,
            last_state: UiState::Hidden,
            theme: Theme::default(),
            headers: BytesMut::new(),
            persist_dir,
            widget_album_art_cache: WidgetAlbumArtCache::new(),
            split_widget_config: None,
            last_widget_fingerprint: None,
        })
    }

    /// Configure the active split-screen widget strip. `None` or an `Off` mode
    /// disables strip drawing. A changed configuration repaints the next frame.
    pub fn set_split_widget_config(&mut self, config: Option<SplitConfig>) {
        let normalized = config.filter(|config| config.mode != SplitMode::Off && !config.widgets.as_slice().is_empty());
        if self.split_widget_config != normalized {
            self.split_widget_config = normalized;
            self.last_state = UiState::Hidden;
            self.last_widget_fingerprint = None;
        }
    }

    /// Number of album-art decode attempts made by this renderer session.
    pub fn widget_album_art_decode_count(&self) -> usize {
        self.widget_album_art_cache.decode_count()
    }

    /// Switching repaints the next state even if it was the last one drawn.
    pub fn set_theme(&mut self, theme: Theme) {
        if self.theme != theme {
            self.theme = theme;
            // The Day ops load a differently matted logo under the same id.
            self.fb.clear_assets();
            self.last_state = UiState::Hidden;
        }
    }

    fn render_framebuffer(&mut self, state: UiState, reset: bool) -> UiResult<()> {
        if state == UiState::Hidden {
            return Ok(());
        }
        let strip_config = self
            .split_widget_config
            .filter(|_| state.allows_split_widget_strip());
        let widget_fingerprint = strip_config.map(|config| crate::live_widget_fingerprint_for(&config));
        if !reset && self.last_state == state && self.last_widget_fingerprint == widget_fingerprint {
            return Ok(());
        }

        if reset {
            self.fb.reset(self.width, self.height, self.dpi);
        }
        let mut ops = state.as_ops(self.width, self.height, self.dpi);
        self.theme.apply(&mut ops);
        self.fb.execute(&ops)?;
        if let Some(config) = strip_config {
            let context = crate::live_widget_card_context();
            self.render_split_widget_strip_with_context(&config, &context)?;
        }
        self.last_state = state;
        self.last_widget_fingerprint = widget_fingerprint;
        Ok(())
    }

    /// Render the live split-screen widget strip using the renderer's
    /// persistent album-art cache and the current live in-memory snapshots.
    pub fn render_live_split_widget_strip(&mut self, config: &SplitConfig) -> UiResult<()> {
        let context = crate::live_widget_card_context();
        self.render_split_widget_strip_with_context(config, &context)
    }

    /// Render the split-screen widget strip for `config` with an explicit
    /// context. Uses the persistent renderer-session album-art cache.
    pub fn render_split_widget_strip_with_context(&mut self, config: &SplitConfig, context: &WidgetCardContext) -> UiResult<()> {
        if config.mode == SplitMode::Off {
            return Ok(());
        }
        let width = self.width.max(0) as u32;
        let height = self.height.max(0) as u32;
        let layout = SplitLayout::compute(config, width, height);
        let Some(strip) = layout.strip_rect() else {
            return Ok(());
        };
        let mut kinds = Vec::with_capacity(layout.widget_rects().len());
        for widget in layout.widget_rects() {
            kinds.push(widget_kind(widget.id));
        }
        if kinds.is_empty() {
            return Ok(());
        }
        let pager = WidgetStripPager::new(config.mode, strip, &kinds);
        let page = format_pager_page(&pager, context);
        render_widget_strip_with_cache(
            &mut self.fb,
            &page,
            strip,
            config.mode,
            self.dpi,
            self.theme,
            &mut self.widget_album_art_cache,
        )?;
        Ok(())
    }

    #[trace_time(warn)]
    pub fn update(&mut self, state: UiState) -> UiResult<()> {
        self.render_framebuffer(state, false)
    }

    pub fn avcc_config(&mut self) -> UiResult<AvccConfig> {
        Ok(AvccConfig {
            nal_size_len: 4,
            sps_pps: self.headers.as_mut().into(),
        })
    }

    fn encode(&mut self) -> UiResult<BytesMut> {
        let mut access_unit = BytesMut::new();
        // Build a fresh encoder per encode through the selection interface
        // (`Auto` resolves to the preferred CPU backend, the `catplay_intra`
        // encoder) and drop it afterwards, so no encoder memory is retained
        // between UI frames. The effective backend feeds the keyframe cache key.
        let (mut h264, effective_backend): (DashboardH264Encoder, _) =
            catplay_fb::create_dashboard_h264_encoder(self.width, self.height, self.fps as _, H264EncoderBackend::Auto)?;
        self.encoder_backend = effective_backend;
        let (width, height) = (self.width as usize, self.height as usize);
        let frame = Frame::rgb(width, height, width * 4, RgbFormat::Rgba32, Canvas::as_rgba(self.fb.framebuffer()))
            .map_err(H264FrameBufferError::from)?;
        h264.encode(frame, EncodeOptions { force_keyframe: true }, &mut access_unit)?;

        // The shared contract emits one access unit with SPS/PPS for IDRs.
        // Cache the headers for the AVCC config and keyframe cache and hand
        // back only the IDR packet. A backend that omits parameter sets (for
        // example a later Cedrus capture buffer) keeps the last headers.
        demux_access_unit(&mut self.headers, &access_unit)
    }

    fn cache_file(&self, state: &UiState) -> Option<KeyframeCacheFile> {
        let name = self.theme.cache_file_name(state.cache_file_name()?);
        Some(KeyframeCacheFile::new(self.persist_dir.as_ref()?.join(name)))
    }

    fn keyframe_cache_key(&self, state: &UiState) -> KeyframeCacheKey {
        KeyframeCacheKey {
            hash: self.theme.cache_hash(state.cache_hash()),
            width: self.width as u32,
            height: self.height as u32,
            dpi: self.dpi.round() as u32,
            // Bump the policy version when effective encoder settings change.
            encoder_config: format!("{}-carplay-v1:fps={}", self.encoder_backend.as_str(), self.fps),
        }
    }

    fn frame_from_keyframe_entry(&self, entry: KeyframeCacheEntry, latency: Duration) -> Option<EncodedVideoFrame> {
        let mut data = BytesMut::from(entry.keyframe.as_slice());
        let nal_offsets = match annexb_nal_chunks(&mut data) {
            Ok(chunks) => chunks,
            Err(err) => {
                warn!("Ignoring keyframe cache entry with malformed Annex-B data: {err}");
                return None;
            }
        };
        Some(EncodedVideoFrame {
            pts: Pts(Instant::now() + latency),
            width: self.width as _,
            height: self.height as _,
            data,
            config: Some(AvccConfigExtended {
                hevc: false,
                avcc: AvccConfig {
                    nal_size_len: 4,
                    sps_pps: BytesMut::from(entry.sps_pps.as_slice()).into(),
                },
                video_latency: Duration::ZERO,
                width: self.width as _,
                height: self.height as _,
                respect_timestamps: true,
                view_rect: None,
            }),
            nal_offsets: Some(nal_offsets),
            is_keyframe: Some(true),
            chacha_tag_buf: BytesMut::new(),
            header_buf: BytesMut::new(),
        })
    }

    fn try_load_keyframe_cache(&self, state: &UiState, latency: Duration) -> Option<EncodedVideoFrame> {
        let Some(_cache_file_name) = state.cache_file_name() else {
            return None;
        };
        let Some(cache) = self.cache_file(state) else {
            info!("{state} keyframe cache disabled: persist_dir is not configured");
            return None;
        };

        match cache.load(&self.keyframe_cache_key(state)) {
            Ok(entry) => {
                info!("Loaded {state} keyframe cache from {}", cache.path().display());
                self.frame_from_keyframe_entry(entry, latency)
            }
            Err(KeyframeCacheFileError::NotFound) => {
                info!("{state} keyframe cache not found at {}", cache.path().display());
                None
            }
            Err(KeyframeCacheFileError::OutOfDate) => {
                info!("{state} keyframe cache is out of date at {}", cache.path().display());
                None
            }
            Err(err) => {
                warn!("Failed to load {state} keyframe cache from {}: {err}", cache.path().display());
                None
            }
        }
    }

    fn store_keyframe_cache(&self, state: &UiState, frame: &BytesMut) {
        let Some(_cache_file_name) = state.cache_file_name() else {
            return;
        };
        let Some(cache) = self.cache_file(state) else {
            return;
        };

        let entry = KeyframeCacheEntry {
            sps_pps: self.headers.to_vec(),
            keyframe: frame.to_vec(),
        };
        match cache.store(&self.keyframe_cache_key(state), &entry) {
            Ok(()) => info!("Stored {state} keyframe cache at {}", cache.path().display()),
            Err(err) => warn!("Failed to store {state} keyframe cache at {}: {err}", cache.path().display()),
        }
    }

    #[trace_time(warn)]
    pub fn render_and_encode_frame(&mut self, state: UiState, latency: Duration, reset: bool) -> UiResult<EncodedVideoFrame> {
        if state.cache_file_name().is_some() {
            info!("UI renderer requested cacheable state {state}");
        }

        let widget_strip_active = self.split_widget_config.is_some();
        if !reset
            && !widget_strip_active
            && let Some(frame) = self.try_load_keyframe_cache(&state, latency)
        {
            self.last_state = state;
            return Ok(frame);
        }

        self.render_framebuffer(state.clone(), reset)?;
        let mut frame = self.encode()?;
        let config = self.avcc_config()?;
        // Describe the NALs actually present in the packet instead of
        // assuming one four-byte-prefixed IDR.
        let nal_offsets = annexb_nal_chunks(&mut frame)?;

        if state.cache_file_name().is_some() {
            info!("Generated {state} keyframe live");
        }
        if !widget_strip_active {
            self.store_keyframe_cache(&state, &frame);
        }

        Ok(EncodedVideoFrame {
            pts: Pts(Instant::now() + latency),
            width: self.width as _,
            height: self.height as _,
            data: frame,
            config: Some(AvccConfigExtended {
                hevc: false,
                avcc: config,
                video_latency: Duration::ZERO, // Ignored
                width: self.width as _,
                height: self.height as _,
                respect_timestamps: true,
                view_rect: None,
            }),
            nal_offsets: Some(nal_offsets),
            is_keyframe: Some(true),
            chacha_tag_buf: BytesMut::new(),
            header_buf: BytesMut::new(),
        })
    }

    #[trace_time(warn)]
    pub fn encode_frame(&mut self, latency: Duration) -> UiResult<EncodedVideoFrame> {
        self.render_and_encode_frame(self.last_state.clone(), latency, false)
    }

    #[cfg(test)]
    pub fn export_img_to_disk(&mut self, path: PathBuf) -> UiResult<()> {
        self.fb.export_to_disk(path)?;
        Ok(())
    }

    pub fn export_h264_to_disk(&mut self, path: PathBuf) -> UiResult<()> {
        let mut out = BytesMut::new();
        let encoded = self.encode()?;
        out.extend_from_slice(&self.headers);
        out.extend_from_slice(&encoded);
        std::fs::write(path, out)?;

        Ok(())
    }
}

fn widget_kind(id: WidgetId) -> WidgetKind {
    match id {
        WidgetId::Clock => WidgetKind::Clock,
        WidgetId::Connection => WidgetKind::Link,
        WidgetId::Audio => WidgetKind::Audio,
        WidgetId::Media => WidgetKind::Media,
        WidgetId::Network => WidgetKind::Network,
    }
}

/// Split one encoder access unit and keep the dashboard's cached headers.
///
/// The SPS/PPS, when present, replace the cached headers; an IDR-only buffer
/// (a backend that joins the parameter sets only into its first buffer) leaves
/// them untouched. The returned packet is always exactly the single IDR.
fn demux_access_unit(headers: &mut BytesMut, access_unit: &[u8]) -> UiResult<BytesMut> {
    let demuxed = demux_annexb_packet(access_unit)?;
    if !demuxed.headers().is_empty() {
        headers.clear();
        for header in demuxed.headers() {
            headers.extend_from_slice(header.as_annexb());
        }
    }
    Ok(BytesMut::from(demuxed.frame().as_annexb()))
}

/// Derive the transmitter's NAL chunk table from an Annex-B packet.
///
/// The only consumer is `ScreenFrame::video_proxied` -> `AnnexBConverter` ->
/// `AnnexBIter::Cached` with `AnnexBCacheVerifyKind::AnnexB`, which accepts
/// only four-byte prefixes and rewrites them in place assuming the first
/// prefix starts at offset zero. This helper therefore hands back the packet
/// in that canonical shape: every start code is four bytes and leading zero
/// padding is dropped. Three-byte and mixed start codes are valid H.264
/// Annex-B, so they are rebuilt with four-byte prefixes instead of rejected;
/// the NAL payloads are unchanged. [`split_annexb_nals`] is the same parser
/// the dashboard demux uses.
///
/// Malformed Annex-B is an error instead of a guessed chunk: callers must
/// never hand the transmitter offsets that disagree with the payload. The
/// keyframe-cache caller treats that like any other unusable cache entry
/// (warn and regenerate), while a freshly encoded frame propagates it.
fn annexb_nal_chunks(data: &mut BytesMut) -> Result<Vec<NalChunk>, AnnexBError> {
    let nals = split_annexb_nals(data)?;
    // The NALs are contiguous subslices covering the end of `data`, so this is
    // the leading zero padding that `split_annexb_nals` allows but the
    // transmitter's fast path would leave in front of the first length prefix.
    let leading_padding = data.len() - nals.iter().map(|nal| nal.as_annexb().len()).sum::<usize>();

    if leading_padding == 0 && nals.iter().all(|nal| nal.start_code_len() == 4) {
        // Common case: already canonical, describe it in place.
        let mut prefix_start = 0;
        return Ok(nals
            .into_iter()
            .map(|nal| {
                let chunk = NalChunk {
                    prefix_start,
                    prefix_len: 4,
                    data_size: nal.payload().len(),
                };
                prefix_start += chunk.prefix_len + chunk.data_size;
                chunk
            })
            .collect());
    }

    // Rebuild with canonical four-byte start codes, dropping leading padding.
    let nal_count = nals.len();
    let mut normalized = BytesMut::with_capacity(data.len() + nal_count);
    let mut chunks = Vec::with_capacity(nal_count);
    for nal in nals {
        let prefix_start = normalized.len();
        normalized.extend_from_slice(&[0, 0, 0, 1]);
        normalized.extend_from_slice(nal.payload());
        chunks.push(NalChunk {
            prefix_start,
            prefix_len: 4,
            data_size: nal.payload().len(),
        });
    }
    *data = normalized;
    Ok(chunks)
}

#[test]
fn test_render() {
    use catplay_tracing::logger::setup_test_logger;
    setup_test_logger(true);
    let mut renderer = UiRenderer::new(1920, 720, 60, 168.0, None).unwrap();
    renderer
        .update(UiState::Connecting {
            device: "Test".into(),
            ticks: 2,
        })
        .unwrap();
    renderer.export_img_to_disk("test.png".into()).unwrap();
    renderer.export_h264_to_disk("test.h264".into()).unwrap();
}

#[test]
fn test_rendered_frame_can_be_serialized_by_transmitter() {
    use catplay_carplay::{clock::MediaClockSession, screen::ScreenFrame};

    let mut renderer = UiRenderer::new(800, 480, 60, 160.0, None).unwrap();
    let frame = renderer
        .render_and_encode_frame(
            UiState::Connecting {
                device: "Test".into(),
                ticks: 0,
            },
            Duration::ZERO,
            false,
        )
        .unwrap();

    assert!(!frame.data.is_empty(), "intra must emit the first frame without requiring a flush");

    ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new())
        .expect("renderer output must be accepted by the transmitter NAL serializer");
}

#[test]
fn test_waiting_for_connection_keyframe_cache_cycle() {
    use catplay_tracing::logger::setup_test_logger;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    setup_test_logger(true);

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let persist_dir = std::env::temp_dir().join(format!("catplay-ui-cache-test-{}-{unique}", std::process::id()));
    std::fs::create_dir(&persist_dir).unwrap();

    let mut renderer = UiRenderer::new(1920, 720, 60, 168.0, Some(persist_dir.clone())).unwrap();
    renderer
        .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
        .unwrap();

    let cache_file = persist_dir.join("catplay_welcome.h264");
    assert!(cache_file.exists());

    renderer
        .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
        .unwrap();

    let _ = std::fs::remove_file(cache_file);
    let _ = std::fs::remove_dir(persist_dir);
}

#[test]
fn native_dashboard_pages_encode_as_transmitter_frames() {
    use crate::ui::native_dashboard::{
        menu::Page,
        presentation::{Status, View},
    };
    use catplay_carplay::{clock::MediaClockSession, screen::ScreenFrame};
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    for page in [Page::Home, Page::Connections, Page::Diagnostics, Page::About] {
        let state = UiState::NativeDashboard(View::new(page, 0, Status::default()));
        assert!(state.cache_file_name().is_none());
        let frame = renderer
            .render_and_encode_frame(state, Duration::ZERO, false)
            .unwrap();
        assert!(!frame.data.is_empty());
        ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new()).expect("dashboard keyframe must serialize");
    }
}

#[test]
fn native_dashboard_pairing_encodes_and_redacts_debug() {
    use catplay_carplay::{clock::MediaClockSession, screen::ScreenFrame};
    let state = UiState::NativePairing {
        token: 1,
        device: "fixture-name".into(),
        pin: Some(123456),
    };
    assert!(!format!("{state:?}").contains("123456"));
    assert!(!format!("{:?}", state.as_ops(800, 480, 160.0)).contains("123456"));
    assert!(state.cache_file_name().is_none());
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    let frame = renderer
        .render_and_encode_frame(state, Duration::ZERO, false)
        .unwrap();
    ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new()).expect("pairing frame serializes");
}

#[test]
#[ignore = "explicit host-only preview export"]
fn native_dashboard_export_preview() {
    use crate::ui::native_dashboard::{
        menu::Page,
        presentation::{Availability, PhoneState, Status, View},
    };
    let out = PathBuf::from(std::env::var_os("CATPLAY_NATIVE_PREVIEW_DIR").expect("preview directory required"));
    assert!(out.is_dir());
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    let status = Status {
        phone: PhoneState::Disconnected,
        bluetooth: Availability::Ready,
        projection: Availability::Inactive,
        ..Status::default()
    };
    for (name, page) in [
        ("home", Page::Home),
        ("connections", Page::Connections),
        ("diagnostics", Page::Diagnostics),
        ("about", Page::About),
    ] {
        renderer
            .update(UiState::NativeDashboard(View::new(page, 1, status)))
            .unwrap();
        renderer
            .export_img_to_disk(out.join(format!("{name}.png")))
            .unwrap();
    }
    renderer
        .update(UiState::NativePairing {
            token: 1,
            device: "Demo phone".into(),
            pin: Some(123456),
        })
        .unwrap();
    renderer
        .export_img_to_disk(out.join("pairing.png"))
        .unwrap();
    renderer.update(UiState::WaitingForConnection).unwrap();
    renderer
        .export_img_to_disk(out.join("waiting.png"))
        .unwrap();
}

#[test]
fn native_dashboard_simulated_handoff_rejects_encoded_stale_frame() {
    use crate::ui::native_dashboard::{
        controller::Controller,
        render_policy::{Completion, RenderPolicy},
    };
    use catplay_carplay::{
        clock::MediaClockSession,
        msg::{Display, HidDevice},
        screen::ScreenFrame,
    };
    let display = Display {
        uuid: "main".into(),
        width_pixels: 800,
        height_pixels: 480,
        ..Default::default()
    };
    let hid = HidDevice {
        uuid: "fixture".into(),
        display_uuid: "main".into(),
        hid_descriptor: catplay_hid::KnobMinimalReport::descriptor().into(),
        ..Default::default()
    };
    let mut controller = Controller::negotiate(&display, &[hid]).unwrap();
    let mut policy = RenderPolicy::new(1);
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    let t = Instant::now();
    controller.activate();
    policy.request(1, UiState::NativeDashboard(controller.view().unwrap()));
    let old = policy.next().unwrap();
    let old_frame = renderer
        .render_and_encode_frame(old.view, Duration::ZERO, false)
        .unwrap();
    // Phone ownership changes while the worker's completion is outstanding.
    controller.deactivate();
    policy.set_epoch(2);
    assert_eq!(policy.complete(old.ticket, true), Completion::Discard);
    assert!(!policy.can_present(old.ticket));
    drop(old_frame);
    // The old input and old ticket cannot affect the new native session.
    controller.activate();
    policy.set_epoch(3);
    policy.request(3, UiState::NativeDashboard(controller.view().unwrap()));
    let job = policy.next().unwrap();
    let view = controller.view().unwrap();
    let frame = renderer
        .render_and_encode_frame(job.view, Duration::ZERO, false)
        .unwrap();
    assert_eq!(policy.complete(job.ticket, true), Completion::Present);
    ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new()).unwrap();
    assert!(policy.delivered(job.ticket));
    let visible = t + Duration::from_millis(10);
    controller.presented(view, visible);
    controller.input("fixture", &[0, 0], Some(t), visible);
    controller.input("fixture", &[1, 0], Some(visible), visible);
    assert_eq!(controller.view(), Some(view));
    assert!(!policy.can_present(old.ticket));
}

fn annexb_chunks(packet: &[u8]) -> Result<(Vec<u8>, Vec<NalChunk>), AnnexBError> {
    let mut data = BytesMut::from(packet);
    let chunks = annexb_nal_chunks(&mut data)?;
    Ok((data.to_vec(), chunks))
}

#[test]
fn annexb_nal_chunks_describes_four_byte_start_code() {
    let packet = [&[0, 0, 0, 1, 0x65][..], &[0x11; 6]].concat();
    let (data, chunks) = annexb_chunks(&packet).unwrap();
    assert_eq!(data, packet);
    assert_eq!(
        chunks,
        vec![NalChunk {
            prefix_start: 0,
            prefix_len: 4,
            data_size: 7,
        }]
    );
}

#[test]
fn annexb_nal_chunks_normalizes_three_byte_start_code() {
    let packet = [&[0, 0, 1, 0x65][..], &[0x22; 5]].concat();
    let (data, chunks) = annexb_chunks(&packet).unwrap();
    assert_eq!(data, [&[0, 0, 0, 1, 0x65][..], &[0x22; 5]].concat());
    assert_eq!(
        chunks,
        vec![NalChunk {
            prefix_start: 0,
            prefix_len: 4,
            data_size: 6,
        }]
    );
}

#[test]
fn annexb_nal_chunks_normalizes_mixed_start_code_lengths() {
    let sps = [&[0, 0, 0, 1, 0x67][..], &[0x42, 0x00, 0x1e]].concat();
    let pps = [&[0, 0, 1, 0x68][..], &[0xce, 0x3c]].concat();
    let idr = [&[0, 0, 0, 1, 0x65][..], &[0x88, 0x84]].concat();
    let packet = [sps, pps, idr].concat();
    let (data, chunks) = annexb_chunks(&packet).unwrap();
    assert_eq!(
        data,
        [
            &[0, 0, 0, 1, 0x67][..],
            &[0x42, 0x00, 0x1e],
            &[0, 0, 0, 1, 0x68],
            &[0xce, 0x3c],
            &[0, 0, 0, 1, 0x65],
            &[0x88, 0x84],
        ]
        .concat()
    );
    assert_eq!(
        chunks,
        vec![
            NalChunk {
                prefix_start: 0,
                prefix_len: 4,
                data_size: 4,
            },
            NalChunk {
                prefix_start: 8,
                prefix_len: 4,
                data_size: 3,
            },
            NalChunk {
                prefix_start: 15,
                prefix_len: 4,
                data_size: 3,
            },
        ]
    );
}

#[test]
fn annexb_nal_chunks_describes_multi_nal_packet() {
    let aud = [&[0, 0, 1, 0x09][..], &[0xf0]].concat();
    let sei = [&[0, 0, 0, 1, 0x06][..], &[0x05, 0x01]].concat();
    let idr = [&[0, 0, 1, 0x65][..], &[0xaa; 4]].concat();
    let packet = [aud, sei, idr].concat();
    let (data, chunks) = annexb_chunks(&packet).unwrap();
    assert_eq!(
        data,
        [
            &[0, 0, 0, 1, 0x09][..],
            &[0xf0],
            &[0, 0, 0, 1, 0x06],
            &[0x05, 0x01],
            &[0, 0, 0, 1, 0x65],
            &[0xaa; 4],
        ]
        .concat()
    );
    assert_eq!(
        chunks,
        vec![
            NalChunk {
                prefix_start: 0,
                prefix_len: 4,
                data_size: 2,
            },
            NalChunk {
                prefix_start: 6,
                prefix_len: 4,
                data_size: 3,
            },
            NalChunk {
                prefix_start: 13,
                prefix_len: 4,
                data_size: 5,
            },
        ]
    );
}

#[test]
fn annexb_nal_chunks_single_idr_covers_exactly_the_packet() {
    let idr_payload = [0x65, 0x88, 0x84, 0x21, 0xa0];
    let packet = [&[0, 0, 1][..], &idr_payload].concat();
    let (data, chunks) = annexb_chunks(&packet).unwrap();
    assert_eq!(data, [&[0, 0, 0, 1][..], &idr_payload].concat());
    assert_eq!(chunks.len(), 1);
    let chunk = chunks[0];
    assert_eq!(chunk.prefix_start, 0);
    assert_eq!(chunk.prefix_len, 4);
    assert_eq!(chunk.data_size, idr_payload.len());
    assert_eq!(&data[chunk.prefix_start + chunk.prefix_len..][..chunk.data_size], &idr_payload);
}

#[test]
fn annexb_nal_chunks_drops_leading_zero_padding() {
    // Two zero bytes of padding, then a four-byte start code.
    let packet = [&[0, 0][..], &[0, 0, 0, 1, 0x65, 0xaa]].concat();
    let (data, chunks) = annexb_chunks(&packet).unwrap();
    assert_eq!(data, [0, 0, 0, 1, 0x65, 0xaa]);
    assert_eq!(
        chunks,
        vec![NalChunk {
            prefix_start: 0,
            prefix_len: 4,
            data_size: 2,
        }]
    );
}

#[test]
fn annexb_nal_chunks_rejects_malformed_packets() {
    assert!(annexb_chunks(&[]).is_err());
    assert!(annexb_chunks(&[0x12, 0x34, 0x56]).is_err());
    // A start code without a NAL header byte.
    assert!(annexb_chunks(&[0, 0, 1]).is_err());
}

#[test]
fn demux_access_unit_keeps_headers_for_idr_only_buffers() {
    let sps = [&[0, 0, 0, 1, 0x67][..], &[0x42, 0x00, 0x1e]].concat();
    let pps = [&[0, 0, 0, 1, 0x68][..], &[0xce, 0x3c]].concat();
    let idr = [&[0, 0, 0, 1, 0x65][..], &[0x88, 0x84]].concat();
    let cached = [sps.clone(), pps.clone()].concat();

    let mut headers = BytesMut::new();
    let seeded = [sps.clone(), pps.clone(), idr.clone()].concat();
    let frame = demux_access_unit(&mut headers, &seeded).unwrap();
    assert_eq!(headers, BytesMut::from(cached.as_slice()));
    assert_eq!(frame, BytesMut::from(idr.as_slice()));

    // A later capture buffer may carry only the IDR: the cached headers stay.
    let frame = demux_access_unit(&mut headers, &idr).unwrap();
    assert_eq!(
        headers,
        BytesMut::from(cached.as_slice()),
        "an IDR-only buffer must keep the last headers"
    );
    assert_eq!(frame, BytesMut::from(idr.as_slice()));

    // A fresh parameter set replaces them instead of appending.
    let fresh_sps = [&[0, 0, 0, 1, 0x67][..], &[0x4d, 0x00, 0x1f]].concat();
    let fresh_pps = [&[0, 0, 0, 1, 0x68][..], &[0xce, 0x3d]].concat();
    let refreshed = [fresh_sps.clone(), fresh_pps.clone(), idr.clone()].concat();
    demux_access_unit(&mut headers, &refreshed).unwrap();
    assert_eq!(headers, BytesMut::from([fresh_sps, fresh_pps].concat().as_slice()));
}

/// Run a packet through the same chunking the renderer uses, then through the
/// transmitter serializer. Returns the AVCC payload the transmitter produces.
fn proxied_avcc(packet: &[u8]) -> Result<Vec<u8>, String> {
    use catplay_carplay::{clock::MediaClockSession, screen::ScreenFrame};

    let mut data = BytesMut::from(packet);
    let nal_offsets = annexb_nal_chunks(&mut data).map_err(|err| format!("chunk table: {err}"))?;
    let frame = EncodedVideoFrame {
        pts: Pts(Instant::now()),
        width: 800,
        height: 480,
        data,
        config: None,
        nal_offsets: Some(nal_offsets),
        is_keyframe: Some(true),
        chacha_tag_buf: BytesMut::new(),
        header_buf: BytesMut::new(),
    };
    let screen = ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new()).map_err(|err| format!("transmitter: {err:?}"))?;
    Ok(screen.data.to_vec())
}

fn avcc(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

#[test]
fn video_proxied_accepts_four_byte_prefixes_end_to_end() {
    let idr = [0x65, 0x88, 0x84, 0x21];
    let packet = [&[0, 0, 0, 1][..], &idr[..]].concat();
    assert_eq!(proxied_avcc(&packet).unwrap(), avcc(&[&idr]));
}

#[test]
fn video_proxied_normalizes_three_byte_prefixes_end_to_end() {
    let idr = [0x65, 0x88, 0x84];
    let packet = [&[0, 0, 1][..], &idr[..]].concat();
    assert_eq!(proxied_avcc(&packet).unwrap(), avcc(&[&idr]));
}

#[test]
fn video_proxied_normalizes_mixed_prefixes_end_to_end() {
    let sps = [0x67, 0x42, 0x00, 0x1e];
    let pps = [0x68, 0xce, 0x3c];
    let idr = [0x65, 0x88, 0x84];
    let packet = [&[0, 0, 0, 1][..], &sps[..], &[0, 0, 1], &pps[..], &[0, 0, 0, 1], &idr[..]].concat();
    assert_eq!(proxied_avcc(&packet).unwrap(), avcc(&[&sps, &pps, &idr]));
}

#[test]
fn video_proxied_describes_multi_nal_four_byte_packet_end_to_end() {
    let aud = [0x09, 0xf0];
    let sei = [0x06, 0x05, 0x01];
    let idr = [0x65, 0xaa, 0xaa, 0xaa, 0xaa];
    let packet = [&[0, 0, 0, 1][..], &aud[..], &[0, 0, 0, 1], &sei[..], &[0, 0, 0, 1], &idr[..]].concat();
    assert_eq!(proxied_avcc(&packet).unwrap(), avcc(&[&aud, &sei, &idr]));
}

#[test]
fn video_proxied_single_idr_end_to_end() {
    let idr = [0x65, 0x88, 0x84, 0x21, 0xa0];
    let packet = [&[0, 0, 1][..], &idr[..]].concat();
    assert_eq!(proxied_avcc(&packet).unwrap(), avcc(&[&idr]));
}

#[test]
fn video_proxied_drops_leading_zero_padding_end_to_end() {
    let idr = [0x65, 0xaa];
    let packet = [&[0, 0][..], &[0, 0, 0, 1], &idr[..]].concat();
    assert_eq!(proxied_avcc(&packet).unwrap(), avcc(&[&idr]));
}

#[test]
fn video_proxied_rejects_malformed_packets_end_to_end() {
    assert!(proxied_avcc(&[]).is_err());
    assert!(proxied_avcc(&[0x12, 0x34, 0x56]).is_err());
    assert!(proxied_avcc(&[0, 0, 1]).is_err());
}

#[cfg(test)]
mod layout_designer_capture_tests {
    use super::*;
    use crate::ui::native_dashboard::designer::Designer;
    use catplay_fb::split_screen::SplitConfig;

    /// Renders every preset at the i30 and two big-screen geometries and, when
    /// `CATPLAY_NATIVE_PREVIEW_DIR` is set, saves the framebuffers as PNG.
    #[test]
    fn layout_designer_renders_every_preset_on_each_display() {
        for (w, h) in [(800, 480), (1920, 720), (2560, 1600)] {
            for (name, mode) in [("fullscreen", "off"), ("widgets-right", "side"), ("widgets-left", "left"), ("bottom-strip", "bottom")] {
                let config = SplitConfig::parse(mode, "clock,connection,audio,media,network");
                let state = UiState::NativeLayoutDesigner(Designer::new(config, w, h).view());
                let mut renderer = UiRenderer::new(w as i32, h as i32, 30, 160.0, None).unwrap();
                let frame = renderer.render_and_encode_frame(state, Duration::ZERO, false).unwrap();
                assert!(!frame.data.is_empty());
                if let Some(dir) = std::env::var_os("CATPLAY_NATIVE_PREVIEW_DIR") {
                    renderer
                        .export_img_to_disk(PathBuf::from(dir).join(format!("designer-{name}-{w}x{h}.png")))
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn split_widget_strip_render_path_uses_persistent_album_art_cache() {
    use crate::widget_album_art::test_support::{artwork_snapshot, synthetic_png};
    use crate::widget_cards::WidgetCardContext;
    use catplay_fb::split_screen::SplitConfig;

    let config = SplitConfig::parse("side", "media,clock");
    let context = WidgetCardContext::new().with_album_art(artwork_snapshot(&synthetic_png(48, 48)));
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    renderer
        .render_split_widget_strip_with_context(&config, &context)
        .unwrap();
    renderer
        .render_split_widget_strip_with_context(&config, &context)
        .unwrap();
    assert_eq!(
        renderer.widget_album_art_decode_count(),
        1,
        "unchanged artwork must be decoded once across live strip renders"
    );

    // The active split config is driven through the real framebuffer render path.
    renderer.set_split_widget_config(Some(config));
    renderer.update(UiState::WaitingForConnection).unwrap();
}

#[test]
fn active_split_strip_skips_keyframe_cache_load_and_store() {
    use catplay_fb::split_screen::SplitConfig;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let persist_dir = std::env::temp_dir().join(format!("catplay-strip-cache-test-{}-{unique}", std::process::id()));
    std::fs::create_dir(&persist_dir).unwrap();
    let cache_file = persist_dir.join("catplay_welcome.h264");

    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, Some(persist_dir.clone())).unwrap();
    let first = renderer
        .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
        .unwrap();
    assert!(cache_file.exists());
    let cached = std::fs::read(&cache_file).unwrap();
    let baseline_pixels = Canvas::as_rgba(renderer.fb.framebuffer()).to_vec();

    // A pre-existing cache must not be loaded while the strip is active, and
    // the strip frame must not be persisted over the fullscreen entry.
    let config = SplitConfig::parse("side", "clock");
    renderer.set_split_widget_config(Some(config));
    let split_frame = renderer
        .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
        .unwrap();
    let split_pixels = Canvas::as_rgba(renderer.fb.framebuffer()).to_vec();
    assert_ne!(
        split_pixels, baseline_pixels,
        "active strip must render instead of loading the cached fullscreen frame"
    );
    assert_ne!(
        split_frame.data, first.data,
        "cached fullscreen frame must not be reused with strip active"
    );
    assert_eq!(
        std::fs::read(&cache_file).unwrap(),
        cached,
        "active strip must not overwrite the keyframe cache"
    );

    // With no cache file present, rendering the active strip writes nothing to disk.
    std::fs::remove_file(&cache_file).unwrap();
    renderer.set_split_widget_config(None);
    renderer.set_split_widget_config(Some(config));
    renderer
        .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
        .unwrap();
    assert!(!cache_file.exists(), "active strip must not write a keyframe cache file");

    // Returning to fullscreen repaints the frame without the strip.
    renderer.set_split_widget_config(None);
    renderer
        .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
        .unwrap();
    assert!(cache_file.exists(), "fullscreen frame can be cached again");
    let cleared_pixels = Canvas::as_rgba(renderer.fb.framebuffer()).to_vec();
    assert_eq!(cleared_pixels, baseline_pixels, "clearing split must remove the strip frame");

    let _ = std::fs::remove_file(cache_file);
    let _ = std::fs::remove_dir(persist_dir);
}

#[test]
fn split_to_fullscreen_repaints_and_removes_strip() {
    use catplay_fb::split_screen::SplitConfig;

    let mut baseline = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    baseline.update(UiState::WaitingForConnection).unwrap();
    let baseline_pixels = Canvas::as_rgba(baseline.fb.framebuffer()).to_vec();

    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    renderer.set_split_widget_config(Some(SplitConfig::parse("side", "clock")));
    renderer.update(UiState::WaitingForConnection).unwrap();
    let split_pixels = Canvas::as_rgba(renderer.fb.framebuffer()).to_vec();
    assert_ne!(split_pixels, baseline_pixels, "enabling split must paint the strip");

    renderer.set_split_widget_config(None);
    renderer.update(UiState::WaitingForConnection).unwrap();
    let cleared_pixels = Canvas::as_rgba(renderer.fb.framebuffer()).to_vec();
    assert_eq!(
        cleared_pixels, baseline_pixels,
        "Split -> Fullscreen must repaint without the strip"
    );
}

#[test]
fn widget_strip_suppressed_on_fullscreen_modal_views() {
    use crate::ui::native_dashboard::{
        designer::Designer,
        menu::Page,
        presentation::{Status, View},
    };
    use catplay_fb::split_screen::SplitConfig;

    let config = SplitConfig::parse("side", "clock");
    let states = [
        UiState::NativePairing {
            token: 1,
            device: "Demo phone".into(),
            pin: Some(123456),
        },
        UiState::NativeDashboard(View::new(Page::Home, 0, Status::default())),
        UiState::NativeLayoutDesigner(Designer::new(Default::default(), 800, 480).view()),
        UiState::Pairing {
            device: "Demo phone".into(),
            pin: "123456".into(),
            car_confirms: true,
        },
    ];
    for state in states {
        assert!(!state.allows_split_widget_strip(), "{state} must suppress the widget strip");
        let mut split_renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
        split_renderer.set_split_widget_config(Some(config));
        split_renderer.update(state.clone()).unwrap();
        let split_pixels = Canvas::as_rgba(split_renderer.fb.framebuffer()).to_vec();
        let mut plain_renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
        plain_renderer.update(state.clone()).unwrap();
        let plain_pixels = Canvas::as_rgba(plain_renderer.fb.framebuffer()).to_vec();
        assert_eq!(split_pixels, plain_pixels, "widget strip painted over {state}");
    }
}

#[cfg(test)]
fn session_fill_rects(state: &UiState) -> Vec<(u32, u32, u32, u32, u32)> {
    state
        .as_ops(800, 480, 160.0)
        .into_iter()
        .filter_map(|op| match op {
            catplay_fb::RenderOp::FillRect { rect, rgba } => Some((rect.x, rect.y, rect.w, rect.h, rgba)),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
fn session_texts(state: &UiState) -> Vec<String> {
    state
        .as_ops(800, 480, 160.0)
        .into_iter()
        .filter_map(|op| match op {
            catplay_fb::RenderOp::DrawText { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// Render `state` at the Hyundai 800x480 geometry, encode it as a transmitter
/// frame and, when `CATPLAY_NATIVE_PREVIEW_DIR` is set, save a PNG of the framebuffer.
#[cfg(test)]
fn session_render_and_capture(state: UiState, name: &str) {
    use catplay_carplay::{clock::MediaClockSession, screen::ScreenFrame};
    assert!(state.cache_file_name().is_none());
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    let frame = renderer
        .render_and_encode_frame(state, Duration::ZERO, false)
        .unwrap();
    assert!(!frame.data.is_empty());
    if let Some(dir) = std::env::var_os("CATPLAY_NATIVE_PREVIEW_DIR") {
        renderer
            .export_img_to_disk(PathBuf::from(dir).join(format!("{name}.png")))
            .unwrap();
    }
    ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new()).expect("session frame must serialize");
}

#[test]
fn native_session_home_shows_pages_and_both_exits_at_800x480_and_encodes() {
    use crate::ui::native_dashboard::{
        controller::{SessionButton, SessionView},
        presentation::PhoneState,
    };
    for focus in SessionButton::ALL {
        let state = UiState::NativeSessionHome(SessionView {
            focus,
            phone: PhoneState::Connected,
        });
        // Card fills only; the narrow focus stripe is filtered out.
        let cards: Vec<_> = session_fill_rects(&state)
            .into_iter()
            .filter(|&(_, _, w, _, _)| w > 100)
            .collect();
        let rects: Vec<_> = cards.iter().map(|&(x, y, w, h, _)| (x, y, w, h)).collect();
        assert_eq!(
            rects,
            [(48, 96, 704, 72), (48, 178, 704, 72), (48, 260, 704, 72), (48, 351, 344, 101), (408, 351, 344, 101)],
            "{focus:?}"
        );
        let focused: Vec<_> = cards.iter().enumerate().filter(|(_, c)| c.4 == 0x214B4BFF).map(|(i, _)| i).collect();
        assert_eq!(focused, [focus.index()], "{focus:?}: exactly one focused button");
        let texts = session_texts(&state);
        for label in ["CatPlay", "Connections", "Connected", "Diagnostics", "About", "Resume CarPlay", "Back to car"] {
            assert!(texts.iter().any(|t| t == label), "{label} missing: {texts:?}");
        }
        assert!(!texts.iter().any(|t| t == "Dashboard" || t.contains("Pair")), "{texts:?}");
        let name = format!("session-home-{focus:?}").to_lowercase();
        session_render_and_capture(state, &name);
    }
}

#[test]
fn native_session_pages_show_back_and_never_offer_pairing() {
    use crate::ui::native_dashboard::{
        menu::Page,
        presentation::{Status, View},
    };
    for page in [Page::Connections, Page::Diagnostics, Page::About] {
        let state = UiState::NativeSessionPage(View::new(page, 0, Status::default()));
        let texts = session_texts(&state);
        assert!(texts.iter().any(|t| t == "Back"), "{page:?}: {texts:?}");
        assert!(
            !texts.iter().any(|t| t == "Pair new phone" || t == "Pairing open"),
            "{page:?}: {texts:?}"
        );
        session_render_and_capture(state, &format!("session-page-{page:?}").to_lowercase());
    }
}

#[test]
fn pairing_screens_render_encode_and_capture_at_800x480() {
    let native = |device: &str, pin| UiState::NativePairing { token: 1, device: device.into(), pin };
    session_render_and_capture(native("Demo phone", Some(4271)), "pairing-code-leading-zeros");
    session_render_and_capture(native("Demo phone with an extremely long display name", Some(123456)), "pairing-long-name");
    session_render_and_capture(native("Lab phone", None), "pairing-no-code");
    session_render_and_capture(UiState::NativePairingSetup { device: "Demo phone".into() }, "pairing-continue-on-phone");
    session_render_and_capture(
        UiState::Pairing { device: "Demo phone".into(), pin: "004271".into(), car_confirms: false },
        "pairing-fallback-phone-confirms",
    );
    session_render_and_capture(
        UiState::Pairing { device: "Demo phone".into(), pin: "004271".into(), car_confirms: true },
        "pairing-fallback-any-key",
    );
}

#[test]
fn pairing_states_never_debug_print_the_code() {
    let native = UiState::NativePairing { token: 1, device: "Demo".into(), pin: Some(123456) };
    let fallback = UiState::Pairing { device: "Demo".into(), pin: "123456".into(), car_confirms: true };
    for state in [native, fallback] {
        assert!(!format!("{state:?}{state}{}", state.cache_hash()).contains("123456"));
    }
}

#[test]
fn native_phone_picker_screens_draw_at_800x480_and_encode() {
    use crate::phone_picker::{Notice, PhoneId, Snapshot, sample_list};
    use crate::ui::native_dashboard::{
        phones::{Ctx, preview_screens},
        presentation::PhoneState,
    };
    let scenario = |n: u8, edit: &dyn Fn(&mut Snapshot)| {
        let mut s = Snapshot {
            generation: 1,
            list: sample_list(n),
        };
        edit(&mut s);
        s
    };
    let cases: Vec<(&str, Snapshot, bool)> = vec![
        ("empty", scenario(0, &|_| {}), true),
        (
            "three",
            scenario(3, &|s| {
                s.list.entries[0].connected = true;
                s.list.active = Some(s.list.entries[0].id);
                s.list.switching = Some(s.list.entries[2].id);
                s.list.entries[1].name = None;
            }),
            true,
        ),
        ("many", scenario(8, &|s| s.list.notice = Some(Notice::Stale)), true),
        (
            "session",
            scenario(2, &|s| s.list.active = Some(PhoneId(s.list.entries[1].id.0))),
            false,
        ),
        ("held", scenario(2, &|s| s.list.held = true), true),
        (
            "unavailable",
            scenario(0, &|s| {
                s.list.bonds_unavailable = true;
                s.list.linked = true;
            }),
            true,
        ),
    ];
    let mut drawn = 0;
    for (case, snapshot, idle) in &cases {
        let ctx = Ctx {
            snapshot,
            phone: PhoneState::Connected,
            idle: *idle,
            pairing_window: Some(false),
        };
        for (screen, view) in preview_screens(&ctx) {
            let state = UiState::NativePhones(view);
            let texts = session_texts(&state);
            assert!(texts.iter().any(|t| t == "Back" || t == "Cancel"), "{case}/{screen}: {texts:?}");
            assert_eq!(texts.iter().any(|t| t == "Pair new phone"), *idle && screen.starts_with("list"), "{case}/{screen}");
            if *case == "unavailable" {
                assert!(texts.iter().any(|t| t == "Paired phones unavailable"), "{texts:?}");
                assert!(texts.iter().any(|t| t == "Disconnect phone"), "{texts:?}");
            }
            session_render_and_capture(state, &format!("phones-{case}-{screen}"));
            drawn += 1;
        }
    }
    assert!(drawn >= 15, "{drawn}");
}

/// One state per screen builder, with focused, muted and disabled elements.
#[cfg(test)]
fn themed_screens() -> Vec<(&'static str, UiState)> {
    use crate::phone_picker::{Snapshot, sample_list};
    use crate::ui::native_dashboard::{
        controller::{SessionButton, SessionView},
        designer::Designer,
        menu::Page,
        phones::{Ctx, preview_screens},
        presentation::{PhoneState, Status, View},
    };
    let mut screens = vec![
        ("dashboard", UiState::NativeDashboard(View::new(Page::Home, 0, Status::default()))),
        ("about", UiState::NativeDashboard(View::new(Page::About, 0, Status::default()))),
        (
            "session-home",
            UiState::NativeSessionHome(SessionView {
                focus: SessionButton::Resume,
                phone: PhoneState::Connected,
            }),
        ),
        (
            "pairing",
            UiState::NativePairing { token: 1, device: "Demo phone".into(), pin: Some(4271) },
        ),
        ("pairing-setup", UiState::NativePairingSetup { device: "Demo phone".into() }),
        (
            "pairing-fallback",
            UiState::Pairing { device: "Demo phone".into(), pin: "004271".into(), car_confirms: true },
        ),
        ("designer", UiState::NativeLayoutDesigner(Designer::new(Default::default(), 1920, 720).view())),
    ];
    let mut snapshot = Snapshot { generation: 1, list: sample_list(3) };
    snapshot.list.entries[0].connected = true;
    let ctx = Ctx { snapshot: &snapshot, phone: PhoneState::Connected, idle: true, pairing_window: Some(false) };
    for (_, view) in preview_screens(&ctx) {
        screens.push(("phones", UiState::NativePhones(view)));
    }
    screens
}

#[test]
fn day_theme_recolours_every_screen_legibly_without_moving_anything() {
    use crate::ui::native_dashboard::theme::Theme;
    use catplay_fb::RenderOp;

    fn luminance(rgba: u32) -> f64 {
        let channel = |shift: u32| {
            let c = f64::from((rgba >> shift) & 0xFF) / 255.0;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(24) + 0.7152 * channel(16) + 0.0722 * channel(8)
    }

    for (name, state) in themed_screens() {
        let night = state.as_ops(800, 480, 160.0);
        let mut unchanged = night.clone();
        Theme::Night.apply(&mut unchanged);
        assert_eq!(format!("{unchanged:?}"), format!("{night:?}"), "{name}: Night is the original look");

        let mut day = night.clone();
        Theme::Day.apply(&mut day);
        assert_eq!(day.len(), night.len(), "{name}");
        let mut background = 0;
        let mut fills: Vec<(catplay_fb::DirtyRect, u32)> = Vec::new();
        for (night, day) in night.iter().zip(&day) {
            match (night, day) {
                (RenderOp::SetBackground { rgba: n }, RenderOp::SetBackground { rgba: d }) => {
                    assert_ne!(n, d, "{name}: background");
                    background = *d;
                }
                (RenderOp::FillRect { rect: a, rgba: n }, RenderOp::FillRect { rect: b, rgba: d }) => {
                    assert_eq!((a.x, a.y, a.w, a.h), (b.x, b.y, b.w, b.h), "{name}");
                    assert!(n != d || *n == 0x5A6670FF, "{name}: unmapped fill {n:08X}");
                    fills.push((*b, *d));
                }
                (RenderOp::DrawText { text: a, color: n, .. }, RenderOp::DrawText { text, color: d, rect, align, .. }) => {
                    assert_eq!(a, text);
                    assert_ne!(n, d, "{name}: unmapped text colour on {text:?}");
                    let (catplay_fb::Unit::Px(x), catplay_fb::Unit::Px(y)) = (rect.x, rect.y) else {
                        panic!("pixel text positions")
                    };
                    // A point just inside the text's anchor edge.
                    let x = match align {
                        catplay_fb::TextAlign::Left => x + 1.0,
                        catplay_fb::TextAlign::Center => x,
                        catplay_fb::TextAlign::Right => x - 1.0,
                    };
                    let under = fills
                        .iter()
                        .rev()
                        .find(|(r, _)| {
                            x >= r.x as f32 && x < (r.x + r.w) as f32 && y >= r.y as f32 && y < (r.y + r.h) as f32
                        })
                        .map_or(background, |(_, rgba)| *rgba);
                    let colour = d.swap_bytes() | 0xFF;
                    let ratio = (luminance(under) + 0.05) / (luminance(colour) + 0.05);
                    // Disabled designer buttons are meant to recede.
                    let minimum = if colour == 0x727D86FF { 3.0 } else { 4.5 };
                    assert!(ratio >= minimum, "{name}: {text:?} contrast {ratio:.2}");
                }
                _ => {}
            }
        }
    }
}

#[test]
fn theme_switch_repaints_the_same_state_and_captures_both() {
    use crate::ui::native_dashboard::theme::Theme;

    let dir = std::env::var_os("CATPLAY_NATIVE_PREVIEW_DIR").map(PathBuf::from);
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    for (name, state) in themed_screens() {
        let mut shots = Vec::new();
        for (theme, suffix) in [(Theme::Night, "night"), (Theme::Day, "day"), (Theme::Night, "night")] {
            renderer.set_theme(theme);
            renderer.update(state.clone()).unwrap();
            shots.push(catplay_fb::Canvas::as_rgba(renderer.fb.framebuffer()).to_vec());
            if let Some(dir) = &dir
                && name != "phones"
            {
                renderer
                    .export_img_to_disk(dir.join(format!("{name}-{suffix}.png")))
                    .unwrap();
            }
        }
        assert_ne!(shots[0], shots[1], "{name}");
        assert_eq!(shots[0], shots[2], "{name}");
    }
}

#[test]
fn day_theme_logo_background_matches_panel_and_night_keeps_charcoal() {
    use crate::ui::native_dashboard::{
        controller::{SessionButton, SessionView},
        menu::Page,
        presentation::{PhoneState, Status, View},
        theme::{DAY_BACKGROUND, Theme},
    };
    use catplay_fb::{RenderOp, resolve_rect};

    let states = [
        ("dashboard", UiState::NativeDashboard(View::new(Page::Home, 0, Status::default()))),
        (
            "session-home",
            UiState::NativeSessionHome(SessionView {
                focus: SessionButton::Resume,
                phone: PhoneState::Connected,
            }),
        ),
    ];
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, None).unwrap();
    for (name, state) in states {
        for (theme, background) in [(Theme::Night, 0x0E1112FF), (Theme::Day, DAY_BACKGROUND), (Theme::Night, 0x0E1112FF)] {
            renderer.set_theme(theme);
            renderer.update(state.clone()).unwrap();
            let rect = state
                .as_ops(800, 480, 160.0)
                .into_iter()
                .find_map(|op| match op {
                    RenderOp::BlitAsset { id, rect } if id == "logo" => Some(resolve_rect(rect, 800, 480, 160.0)),
                    _ => None,
                })
                .unwrap();
            let pixels = renderer.fb.framebuffer().rgba();
            let sample = |x: u32, y: u32| {
                let i = ((y as usize) * 800 + x as usize) * 4;
                pixels[i..i + 4].to_vec()
            };
            for (x, y) in [
                (rect.x, rect.y),
                (rect.x + rect.w - 1, rect.y),
                (rect.x, rect.y + rect.h - 1),
                (rect.x + rect.w - 1, rect.y + rect.h - 1),
                (rect.x + rect.w / 2, rect.y + 1),
            ] {
                assert_eq!(sample(x, y), background.to_be_bytes(), "{name} {theme:?} logo background at {x},{y}");
            }
            assert_ne!(
                sample(rect.x + rect.w / 2, rect.y + rect.h / 2),
                background.to_be_bytes(),
                "{name} {theme:?} logo must be drawn"
            );
        }
    }
}

#[test]
fn day_cache_hash_is_versioned_to_invalidate_old_logo_keyframes() {
    use crate::ui::native_dashboard::theme::Theme;

    let hash = "ui-v2:WaitingForConnection".to_string();
    assert_eq!(Theme::Night.cache_hash(hash.clone()), hash);
    assert_eq!(Theme::Day.cache_hash(hash.clone()), format!("day_v2:{hash}"));
    assert!(!Theme::Day.cache_hash(hash).starts_with("day:"));
}

#[test]
fn welcome_keyframe_cache_is_separate_per_theme() {
    use crate::ui::native_dashboard::theme::Theme;

    let dir = std::env::temp_dir().join(format!("catplay-ui-theme-cache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut renderer = UiRenderer::new(800, 480, 30, 160.0, Some(dir.clone())).unwrap();
    let mut frames = Vec::new();
    for theme in [Theme::Night, Theme::Day, Theme::Night] {
        renderer.set_theme(theme);
        let frame = renderer
            .render_and_encode_frame(UiState::WaitingForConnection, Duration::ZERO, false)
            .unwrap();
        frames.push(frame.data);
    }
    assert_ne!(frames[0], frames[1]);
    assert_eq!(frames[0], frames[2], "Night is served from its own cache");
    assert!(dir.join("catplay_welcome.h264").exists());
    assert!(dir.join("day_catplay_welcome.h264").exists());
    std::fs::remove_dir_all(dir).unwrap();
}
