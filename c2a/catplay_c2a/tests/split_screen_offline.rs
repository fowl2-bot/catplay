//! Offline qualification of single-phone split screen: the real layout, touch
//! router, widget text rasterizer, NV12 compositor and CPU H.264 encoder.
//!
//! The CarPlay picture is a synthetic stand-in and the clock and connection
//! values are injected. Nothing here touches a phone or a head unit, and the
//! live proxy stays unwired. See `docs/SPLIT-SCREEN-OFFLINE-QUALIFICATION.md`.
//!
//! Set `CATPLAY_SPLIT_PREVIEW_DIR` to save PNGs of the decoded encoder output.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use catplay_c2a::split_screen::{SplitScreenRuntime, config_from};
use catplay_fb::nv12_composition::{Nv12ComposeError, Nv12Layout, Nv12Surface, compose_split_nv12};
use catplay_fb::split_screen::{FullscreenReason, LayoutMode, SplitConfig, SplitRect, Touch, WidgetId};
use catplay_fb::{
    Anchor, AssetType, Canvas, DashboardH264Encoder, DirtyRect, EncodeOptions, Frame, H264EncoderBackend, RenderOp, Renderer, RgbFormat,
    TextAlign, UiRect, Unit, create_dashboard_h264_encoder,
};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

const FONT: &[u8] = include_bytes!("../assets/Exo2-Light.otf");

#[derive(Clone, Copy)]
struct Status {
    clock: &'static str,
    connection: &'static str,
}

const STATUS: Status = Status {
    clock: "12:34",
    connection: "Connected",
};

fn renderer(width: u32, height: u32) -> Renderer {
    // At 72 dpi a font size in points is a size in pixels.
    let mut renderer = Renderer::new(width as i32, height as i32, 72.0);
    renderer
        .execute(&[RenderOp::LoadAssetConst {
            id: "font",
            buf: FONT,
            asset_type: AssetType::Font,
        }])
        .unwrap();
    renderer
}

/// One line centred on `cell`, with the top of the line at `top`.
/// `color` is `0xRRGGBBAA`.
fn text(value: &str, cell: SplitRect, top: u32, size: u32, color: u32) -> RenderOp {
    RenderOp::DrawText {
        text: value.into(),
        rect: UiRect {
            // The anchor makes x the centre of the line.
            x: Unit::Px((cell.x + cell.width / 2) as f32),
            y: Unit::Px(top as f32),
            w: Unit::Px(cell.width as f32),
            h: Unit::Px(0.0),
            anchor: Anchor::BaselineCenter,
        },
        align: TextAlign::Center,
        font_id: "font".into(),
        font_size_pt: size as f32,
        // The glyph blender takes 0x00BBGGRR, as in `ui::ui_state`.
        color: color.swap_bytes() & 0x00ff_ffff,
    }
}

/// Draw the widget strip in strip-local pixels. Only clock and connection have
/// data; other widget cells stay empty rather than showing dead controls.
fn draw_strip(renderer: &mut Renderer, strip: SplitRect, widgets: &[(WidgetId, SplitRect)], status: Status) {
    let mut ops = vec![RenderOp::SetBackground { rgba: 0x10141cff }];
    for &(id, rect) in widgets {
        let cell = SplitRect {
            x: rect.x - strip.x,
            y: rect.y - strip.y,
            ..rect
        };
        let (label, value) = match id {
            WidgetId::Clock => ("TIME", status.clock),
            WidgetId::Connection => ("PHONE", status.connection),
            _ => continue,
        };
        ops.push(RenderOp::FillRect {
            rect: DirtyRect {
                x: cell.x + 4,
                y: cell.y + 4,
                w: cell.width - 8,
                h: cell.height - 8,
            },
            rgba: 0x243044ff,
        });
        let size = (cell.height / 3).min(cell.width / 5);
        let top = cell.y + (cell.height - size * 7 / 4) / 2;
        ops.push(text(label, cell, top, size / 2, 0x9fb0c8ff));
        ops.push(text(value, cell, top + size * 3 / 4, size, 0xffffffff));
    }
    renderer.execute(&ops).unwrap();

    // No text may spill into the gap around a cell or be clipped by the strip.
    let pixels = Canvas::as_rgba_u32(renderer.framebuffer());
    let background = pixels[0];
    for &(id, rect) in widgets {
        let (x, y) = (rect.x - strip.x, rect.y - strip.y);
        for row in 0..rect.height {
            for column in 0..rect.width {
                if row < 4 || row >= rect.height - 4 || column < 4 || column >= rect.width - 4 {
                    let at = ((y + row) * strip.width + x + column) as usize;
                    assert_eq!(pixels[at], background, "{id:?} draws outside its card");
                }
            }
        }
    }
}

/// A stand-in for decoded CarPlay video: a grid with a border on all four
/// edges, so cropping or scaling is visible in the output.
fn draw_synthetic_carplay(renderer: &mut Renderer, width: u32, height: u32) {
    let fill = |x, y, w, h, rgba| RenderOp::FillRect {
        rect: DirtyRect { x, y, w, h },
        rgba,
    };
    let mut ops = vec![RenderOp::SetBackground { rgba: 0x1d5c4aff }];
    ops.extend(
        (0..width)
            .step_by(80)
            .map(|x| fill(x, 0, 2, height, 0x3f8f76ff)),
    );
    ops.extend(
        (0..height)
            .step_by(80)
            .map(|y| fill(0, y, width, 2, 0x3f8f76ff)),
    );
    ops.extend([
        fill(0, 0, width, 6, 0xf2c14eff),
        fill(0, height - 6, width, 6, 0xf2c14eff),
        fill(0, 0, 6, height, 0xf2c14eff),
        fill(width - 6, 0, 6, height, 0xf2c14eff),
    ]);
    let screen = SplitRect { x: 0, y: 0, width, height };
    ops.push(text("SYNTHETIC CARPLAY SOURCE", screen, height / 2, height / 16, 0xffffffff));
    ops.push(text(
        &format!("{width} x {height}"),
        screen,
        height / 2 + height / 10,
        height / 16,
        0xffffffff,
    ));
    renderer.execute(&ops).unwrap();
}

/// Tightly packed NV12 plus the scratch needed to fill it from RGBA.
struct Nv12Image {
    width: usize,
    height: usize,
    data: Vec<u8>,
    rgba_scratch: Vec<u8>,
    yuv_scratch: Option<catplay_fb::YuvShadowBuffer>,
}

impl Nv12Image {
    fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width as usize, height as usize);
        Self {
            width,
            height,
            data: vec![0; width * height * 3 / 2],
            rgba_scratch: Vec::new(),
            yuv_scratch: None,
        }
    }

    fn encoder_layout(&self) -> catplay_yuv::Nv12Layout {
        catplay_yuv::Nv12Layout::new(self.width, self.height, self.width).unwrap()
    }

    fn compose_layout(&self) -> Nv12Layout {
        Nv12Layout {
            width: self.width,
            height: self.height,
            y_stride: self.width,
            uv_stride: self.width,
            uv_offset: self.width * self.height,
        }
    }

    fn surface(&self) -> Nv12Surface<'_> {
        Nv12Surface {
            data: &self.data,
            layout: self.compose_layout(),
        }
    }

    fn fill_from(&mut self, renderer: &mut Renderer) {
        let layout = self.encoder_layout();
        let rgba = Canvas::as_rgba(renderer.framebuffer());
        Frame::rgb(self.width, self.height, self.width * 4, RgbFormat::Rgba32, rgba)
            .unwrap()
            .copy_to_nv12(layout, &mut self.data, &mut self.yuv_scratch, &mut self.rgba_scratch)
            .unwrap();
    }
}

/// The strip and CarPlay surfaces for one layout, and the composed display.
struct Pipeline {
    carplay_renderer: Renderer,
    carplay: Nv12Image,
    strip_renderer: Option<(Renderer, Nv12Image)>,
    output: Nv12Image,
}

impl Pipeline {
    fn new(runtime: &SplitScreenRuntime, display: (u32, u32)) -> Self {
        let (width, height) = runtime.carplay_video_size();
        let mut carplay_renderer = renderer(width, height);
        draw_synthetic_carplay(&mut carplay_renderer, width, height);
        let mut carplay = Nv12Image::new(width, height);
        carplay.fill_from(&mut carplay_renderer);
        let strip_renderer = runtime
            .layout()
            .strip_rect()
            .map(|strip| (renderer(strip.width, strip.height), Nv12Image::new(strip.width, strip.height)));
        Self {
            carplay_renderer,
            carplay,
            strip_renderer,
            output: Nv12Image::new(display.0, display.1),
        }
    }

    fn render_strip(&mut self, runtime: &SplitScreenRuntime, status: Status) {
        if let (Some((renderer, _)), Some(strip)) = (&mut self.strip_renderer, runtime.layout().strip_rect()) {
            let widgets: Vec<_> = runtime
                .layout()
                .widget_rects()
                .iter()
                .map(|w| (w.id, w.rect))
                .collect();
            draw_strip(renderer, strip, &widgets, status);
        }
    }

    fn convert_strip(&mut self) {
        if let Some((renderer, image)) = &mut self.strip_renderer {
            image.fill_from(renderer);
        }
    }

    fn compose(&mut self, runtime: &SplitScreenRuntime) -> Result<(), Nv12ComposeError> {
        let layout = self.output.compose_layout();
        let strip = self
            .strip_renderer
            .as_ref()
            .map(|(_, image)| image.surface());
        compose_split_nv12(&mut self.output.data, layout, runtime.layout(), self.carplay.surface(), strip)
    }

    fn encode(&self, encoder: &mut DashboardH264Encoder, out: &mut BytesMut) {
        let frame = Frame::nv12(self.output.encoder_layout(), &self.output.data).unwrap();
        out.clear();
        encoder
            .encode(frame, EncodeOptions { force_keyframe: true }, out)
            .unwrap();
    }
}

fn encoder(width: u32, height: u32) -> DashboardH264Encoder {
    create_dashboard_h264_encoder(width as i32, height as i32, 30, H264EncoderBackend::Auto)
        .unwrap()
        .0
}

fn assert_region(output: &Nv12Image, source: &Nv12Image, at: SplitRect) {
    let (x, y) = (at.x as usize, at.y as usize);
    for row in 0..source.height * 3 / 2 {
        // Chroma rows follow the luma plane in both images.
        let out_row = if row < source.height {
            y + row
        } else {
            output.height + y / 2 + row - source.height
        };
        let out = out_row * output.width + x;
        assert_eq!(
            &output.data[out..out + source.width],
            &source.data[row * source.width..(row + 1) * source.width],
            "row {row} at {at:?}"
        );
    }
}

/// Render, compose, encode, decode and compare. Optionally save the decoded
/// picture.
fn present(runtime: &SplitScreenRuntime, display: (u32, u32), status: Status, png: Option<&str>) -> Vec<u8> {
    let (width, height) = display;
    let mut pipeline = Pipeline::new(runtime, display);
    pipeline.render_strip(runtime, status);
    pipeline.convert_strip();
    pipeline.compose(runtime).unwrap();

    // One viewport, copied unscaled, plus at most one strip cover the display.
    let viewport = runtime.layout().carplay_rect();
    assert_region(&pipeline.output, &pipeline.carplay, viewport);
    let mut covered = viewport.width * viewport.height;
    if let (Some(at), Some((_, strip))) = (runtime.layout().strip_rect(), &pipeline.strip_renderer) {
        assert_region(&pipeline.output, strip, at);
        covered += at.width * at.height;
    }
    assert_eq!(covered, width * height);

    let mut access_unit = BytesMut::new();
    pipeline.encode(&mut encoder(width, height), &mut access_unit);
    let mut decoder = Decoder::new().unwrap();
    let decoded = decoder
        .decode(&access_unit)
        .unwrap()
        .expect("one picture per access unit");
    assert_eq!(decoded.dimensions(), (width as usize, height as usize));
    let mut rgba = vec![0; decoded.rgba8_len()];
    decoded.write_rgba8(&mut rgba);

    let mean_error = decoded
        .y()
        .chunks(decoded.strides().0)
        .zip(pipeline.output.data.chunks_exact(width as usize))
        .flat_map(|(decoded, input)| decoded.iter().zip(input))
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum::<u64>() as f64
        / f64::from(width * height);
    assert!(mean_error < 4.0, "mean luma error {mean_error}");

    if let (Some(name), Some(dir)) = (png, std::env::var_os("CATPLAY_SPLIT_PREVIEW_DIR")) {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut picture = Renderer::new(width as i32, height as i32, 72.0);
        Canvas::as_rgba(picture.framebuffer()).copy_from_slice(&rgba);
        picture.export_to_disk(dir.join(name)).unwrap();
    }
    // Only the strip differs between status values, so return it for comparison.
    pipeline
        .strip_renderer
        .map_or_else(Vec::new, |(_, image)| image.data)
}

fn config(mode: &str) -> SplitConfig {
    let table: toml::Value = toml::from_str(&format!("split_mode = '{mode}'\nsplit_widgets = 'clock,connection'")).unwrap();
    config_from(Some(&table))
}

/// 800x480 is the small target. 1920x720 stands in for a wide head unit; it is
/// not a measured Geely EX5 mode.
const DISPLAYS: [(u32, u32); 2] = [(800, 480), (1920, 720)];

#[test]
fn composes_side_bottom_and_fullscreen_through_the_encoder() {
    for (width, height) in DISPLAYS {
        for (mode, viewport) in [
            ("side", if width == 800 { (600, 480) } else { (1440, 720) }),
            ("bottom", if width == 800 { (800, 360) } else { (1920, 540) }),
            ("off", (width, height)),
        ] {
            let runtime = SplitScreenRuntime::new(config(mode), width, height);
            assert_eq!(runtime.carplay_video_size(), viewport);
            let name = format!("{mode}-{width}x{height}.png");
            let strip = present(&runtime, (width, height), STATUS, Some(&name));
            let waiting = Status {
                clock: "23:59",
                connection: "Waiting",
            };
            let changed = present(&runtime, (width, height), waiting, None);
            assert_eq!(strip != changed, mode != "off", "{mode}: strip follows injected status");
        }
    }
}

/// Runtime plus everything it delivered, in order.
struct Replay {
    runtime: SplitScreenRuntime,
    hid: Vec<(u32, u32, bool)>,
    widgets: Vec<Touch>,
}

impl Replay {
    fn new(mode: &str) -> Self {
        Self {
            runtime: SplitScreenRuntime::new(config(mode), 800, 480),
            hid: Vec::new(),
            widgets: Vec::new(),
        }
    }

    fn drive(&mut self, action: impl FnOnce(&mut SplitScreenRuntime, &mut dyn FnMut(u32, u32, bool)) -> Option<Touch>) {
        let hid = &mut self.hid;
        let widget = action(&mut self.runtime, &mut |x, y, pressed| hid.push((x, y, pressed)));
        self.widgets.extend(widget);
    }

    fn touch(&mut self, samples: &[(u32, u32, bool)]) {
        for &(x, y, pressed) in samples {
            self.drive(|runtime, sink| runtime.touch(x, y, pressed, sink));
        }
    }

    fn take(&mut self) -> (Vec<(u32, u32, bool)>, Vec<Touch>) {
        (std::mem::take(&mut self.hid), std::mem::take(&mut self.widgets))
    }
}

fn widget(id: WidgetId, x: u32, y: u32, pressed: bool, cancelled: bool) -> Touch {
    Touch::Widget {
        id,
        x,
        y,
        pressed,
        cancelled,
    }
}

#[test]
fn replay_drag_release_and_widget_taps() {
    let mut replay = Replay::new("side");
    // A stray release, then a drag from CarPlay into the strip and back out.
    replay.touch(&[(10, 10, false), (100, 100, true), (790, 300, true), (790, 300, false)]);
    assert_eq!(replay.take(), (vec![(100, 100, true), (599, 300, true), (599, 300, false)], vec![]));

    // A widget contact dragged onto CarPlay never reaches the phone.
    replay.touch(&[(700, 300, true), (100, 300, true), (100, 300, false)]);
    let (hid, widgets) = replay.take();
    assert_eq!(hid, []);
    assert_eq!(
        widgets,
        [
            widget(WidgetId::Connection, 100, 60, true, false),
            widget(WidgetId::Connection, 0, 60, true, false),
            widget(WidgetId::Connection, 0, 60, false, false),
        ]
    );
}

#[test]
fn replay_resize_and_reconfiguration_release_exactly_once() {
    let mut replay = Replay::new("side");
    replay.touch(&[(100, 100, true)]);
    replay.drive(|runtime, sink| runtime.set_display(1920, 720, sink));
    // The finger is still down: it owns nothing until it lifts.
    replay.touch(&[(120, 120, true), (120, 120, false)]);
    assert_eq!(replay.take(), (vec![(100, 100, true), (100, 100, false)], vec![]));
    assert_eq!(replay.runtime.carplay_video_size(), (1440, 720));
    replay.touch(&[(1439, 719, true), (1439, 719, false)]);
    assert_eq!(replay.take().0, [(1439, 719, true), (1439, 719, false)]);

    // Moving a held widget cancels it instead of activating it.
    replay.touch(&[(1500, 10, true)]);
    replay.drive(|runtime, sink| runtime.set_config(config("bottom"), sink));
    replay.touch(&[(1500, 10, false)]);
    let (hid, widgets) = replay.take();
    assert_eq!(hid, []);
    assert_eq!(
        widgets,
        [
            widget(WidgetId::Clock, 60, 10, true, false),
            widget(WidgetId::Clock, 60, 10, false, true)
        ]
    );
}

#[test]
fn replay_fault_falls_back_to_fullscreen_and_recovers() {
    let mut replay = Replay::new("side");
    let display = (800, 480);

    // The source is still full size while the layout expects the split viewport.
    let mut pipeline = Pipeline::new(&replay.runtime, display);
    pipeline.carplay = Nv12Image::new(800, 480);
    pipeline.output.data.fill(0x5a);
    assert_eq!(pipeline.compose(&replay.runtime), Err(Nv12ComposeError::Region));
    assert!(pipeline.output.data.iter().all(|&byte| byte == 0x5a));

    replay.touch(&[(100, 100, true)]);
    replay.drive(|runtime, sink| runtime.report_fault(sink));
    replay.touch(&[(100, 100, false)]);
    assert_eq!(replay.take(), (vec![(100, 100, true), (100, 100, false)], vec![]));
    assert_eq!(replay.runtime.layout().mode(), LayoutMode::Fullscreen);
    assert_eq!(replay.runtime.layout().fullscreen_reason(), Some(FullscreenReason::Fault));
    assert_eq!(replay.runtime.carplay_video_size(), display);
    present(&replay.runtime, display, STATUS, Some("fault-fullscreen-800x480.png"));
    replay.touch(&[(700, 300, true), (700, 300, false)]);
    assert_eq!(replay.take(), (vec![(700, 300, true), (700, 300, false)], vec![]));

    replay.drive(|runtime, sink| runtime.clear_fault(sink));
    assert_eq!(replay.runtime.carplay_video_size(), (600, 480));
    present(&replay.runtime, display, STATUS, None);
}

#[test]
fn passthrough_keeps_the_negotiated_viewport_and_raw_touch() {
    let off = [config_from(None), config("off"), config("diagonal"), SplitConfig::parse("side", "")];
    for split in off {
        for (width, height) in DISPLAYS.into_iter().chain([(801, 481), (320, 240)]) {
            let mut runtime = SplitScreenRuntime::new(split, width, height);
            assert_eq!(runtime.carplay_video_size(), (width, height));
            assert_eq!(runtime.layout().strip_rect(), None);
            let mut hid = Vec::new();
            runtime.touch(width - 1, height - 1, true, |x, y, pressed| hid.push((x, y, pressed)));
            assert_eq!(hid, [(width - 1, height - 1, true)]);
        }
    }
    // Too small for a split falls back even when one is configured.
    let small = SplitScreenRuntime::new(config("side"), 480, 272);
    assert_eq!(small.carplay_video_size(), (480, 272));
}

/// Host CPU cost of one 1-Hz strip update and one video frame. Not target
/// hardware timing. Run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn frame_cost() {
    const FRAMES: usize = 120;
    // The renderer logs every op at warn level; no logger is installed here.
    for display in DISPLAYS {
        for mode in ["side", "bottom", "off"] {
            let runtime = SplitScreenRuntime::new(config(mode), display.0, display.1);
            let mut pipeline = Pipeline::new(&runtime, display);
            let mut encoder = encoder(display.0, display.1);
            let mut access_unit = BytesMut::new();
            let mut samples: [Vec<Duration>; 4] = Default::default();
            for _ in 0..FRAMES {
                let mut start = Instant::now();
                let mut lap = |stage: &mut Vec<Duration>| {
                    stage.push(start.elapsed());
                    start = Instant::now();
                };
                pipeline.render_strip(&runtime, STATUS);
                lap(&mut samples[0]);
                pipeline.convert_strip();
                lap(&mut samples[1]);
                pipeline.compose(&runtime).unwrap();
                lap(&mut samples[2]);
                pipeline.encode(&mut encoder, &mut access_unit);
                lap(&mut samples[3]);
            }
            let stages = samples.map(|mut stage| {
                stage.sort_unstable();
                let ms = |index: usize| stage[index].as_secs_f64() * 1000.0;
                format!("{:.3}/{:.3}", ms(FRAMES / 2), ms(FRAMES * 95 / 100))
            });
            println!(
                "{}x{} {mode:6} median/p95 ms: strip {} rgba-to-nv12 {} compose {} encode {} | {} bytes",
                display.0,
                display.1,
                stages[0],
                stages[1],
                stages[2],
                stages[3],
                access_unit.len()
            );
        }
    }
}
