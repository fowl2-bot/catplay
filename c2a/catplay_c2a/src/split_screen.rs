//! Runtime holder for single-phone split screen.
//!
//! Settings come from `catplay.conf`; anything missing or invalid means
//! fullscreen:
//!
//! ```toml
//! [split_screen]
//! split_mode = "side"                 # off, side (strip right), left or bottom
//! split_widgets = "clock,connection"
//! split_strip = 200                   # optional strip thickness in pixels
//! ```
//!
//! The live CarPlay proxy still forwards the iPhone's video unmodified. The
//! overlay tracks the requested and effective split modes, and only reports a
//! split mode as effective when a live backend for it is attached and healthy;
//! otherwise it keeps fullscreen passthrough active.

use catplay_fb::split_screen::{SplitConfig, SplitLayout, SplitMode, SplitScreen, Touch};

/// Why a requested split mode is not effective.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitFallbackReason {
    /// No live NV12 decoder/compositor is attached for a side/left split.
    NoDecoderCompositor,
    /// No NV12 compositor or compatible bottom-strip bitstream backend is attached.
    NoCompatibleBottomStripBackend,
    /// The attached backend reported a fault.
    BackendFault,
    /// The requested layout does not fit the display or has no widgets.
    LayoutFullscreen,
}

impl SplitFallbackReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoDecoderCompositor => "no_decoder_compositor",
            Self::NoCompatibleBottomStripBackend => "no_compatible_bottom_strip_backend",
            Self::BackendFault => "backend_fault",
            Self::LayoutFullscreen => "layout_fullscreen",
        }
    }
}

/// Capabilities of an attached live split-screen backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SplitBackendCapabilities {
    /// Can decode and compose an NV12 split frame for any mode.
    pub nv12_compositor: bool,
    /// Can splice a bottom widget strip onto a compatible H.264 stream.
    pub bottom_strip_splice: bool,
}

/// A live split-screen video backend.
///
/// No production backend is attached by default. Without one, every split mode
/// falls back to raw fullscreen passthrough.
pub trait SplitVideoBackend: Send {
    fn capabilities(&self) -> SplitBackendCapabilities;

    /// False when the backend currently cannot present split output.
    fn healthy(&self) -> bool {
        true
    }
}

/// The active requested and effective split mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SplitRuntimeStatus {
    pub requested_mode: SplitMode,
    pub effective_mode: SplitMode,
    pub fallback_reason: Option<SplitFallbackReason>,
}

/// Read the raw `[split_screen]` table, see [`crate::AppConfig::split_screen`].
pub fn config_from(table: Option<&toml::Value>) -> SplitConfig {
    let value = |key| {
        table
            .and_then(|table| table.get(key))
            .map_or(Some(""), toml::Value::as_str)
    };
    let strip = match table.and_then(|table| table.get("split_strip")) {
        None => Some(None),
        Some(value) => value.as_integer().and_then(|n| u32::try_from(n).ok()).map(Some),
    };
    match (value("split_mode"), value("split_widgets"), strip) {
        (Some(mode), Some(widgets), Some(strip)) => SplitConfig {
            strip,
            ..SplitConfig::parse(mode, widgets)
        },
        _ => SplitConfig::default(),
    }
}

/// Owns the [`SplitScreen`] so that no touch release can be dropped.
///
/// Every method that can produce touch output passes CarPlay samples, including
/// releases caused by a relayout, to `carplay` as `(x, y, pressed)` in viewport
/// pixels. It returns widget samples to the caller.
pub struct SplitScreenRuntime {
    screen: SplitScreen,
}

impl SplitScreenRuntime {
    /// `width` x `height` is the head unit's main display.
    pub fn new(config: SplitConfig, width: u32, height: u32) -> Self {
        Self {
            screen: SplitScreen::new(config, width, height),
        }
    }

    pub fn layout(&self) -> &SplitLayout {
        self.screen.layout()
    }

    /// Video size to request in CarPlay SETUP: the viewport when split, else
    /// the display size unchanged.
    pub fn carplay_video_size(&self) -> (u32, u32) {
        let rect = self.screen.layout().carplay_rect();
        (rect.width, rect.height)
    }

    /// Route one touch sample in display pixels.
    pub fn touch(&mut self, x: u32, y: u32, pressed: bool, carplay: impl FnMut(u32, u32, bool)) -> Option<Touch> {
        deliver(Some(self.screen.touch(x, y, pressed)), carplay)
    }

    #[must_use = "a returned widget release must be handled"]
    pub fn set_config(&mut self, config: SplitConfig, carplay: impl FnMut(u32, u32, bool)) -> Option<Touch> {
        deliver(self.screen.set_config(config), carplay)
    }

    #[must_use = "a returned widget release must be handled"]
    pub fn set_display(&mut self, width: u32, height: u32, carplay: impl FnMut(u32, u32, bool)) -> Option<Touch> {
        deliver(self.screen.set_display(width, height), carplay)
    }

    /// Fall back to fullscreen until [`Self::clear_fault`].
    #[must_use = "a returned widget release must be handled"]
    pub fn report_fault(&mut self, carplay: impl FnMut(u32, u32, bool)) -> Option<Touch> {
        deliver(self.screen.report_fault(), carplay)
    }

    #[must_use = "a returned widget release must be handled"]
    pub fn clear_fault(&mut self, carplay: impl FnMut(u32, u32, bool)) -> Option<Touch> {
        deliver(self.screen.clear_fault(), carplay)
    }
}

fn deliver(touch: Option<Touch>, mut carplay: impl FnMut(u32, u32, bool)) -> Option<Touch> {
    match touch? {
        Touch::CarPlay { x, y, pressed } => {
            carplay(x, y, pressed);
            None
        }
        Touch::Ignored => None,
        widget @ Touch::Widget { .. } => Some(widget),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_fb::split_screen::{LayoutMode, SplitMode, WidgetId};

    fn parsed(body: &str) -> SplitConfig {
        let table: toml::Value = toml::from_str(body).unwrap();
        config_from(Some(&table))
    }

    fn side() -> SplitConfig {
        SplitConfig::parse("side", "clock,audio")
    }

    #[test]
    fn config_reads_both_keys_and_falls_back_to_off() {
        let config = parsed("split_mode = 'bottom'\nsplit_widgets = 'media, clock'");
        assert_eq!(config.mode, SplitMode::Bottom);
        assert_eq!(config.widgets.as_slice(), [WidgetId::Media, WidgetId::Clock]);

        assert_eq!(config_from(None), SplitConfig::default());
        assert_eq!(config_from(Some(&toml::Value::Integer(1))), SplitConfig::default());
        for bad in [
            "",
            "split_widgets = 'clock'",
            "split_mode = 'diagonal'\nsplit_widgets = 'clock'",
            "split_mode = 'side'\nsplit_widgets = 'clock,weather'",
            "split_mode = 1\nsplit_widgets = 'clock'",
            "split_mode = 'side'\nsplit_widgets = ['clock']",
        ] {
            assert_eq!(parsed(bad), SplitConfig::default(), "{bad}");
        }
    }

    #[test]
    fn app_config_accepts_a_split_table_and_tolerates_bad_types() {
        let base = "debug = false\n[mfi]\nselftest = false\n[bluetooth]\nenabled = false\ndevice = ''\nname = ''\n\
                    [wifi]\nenabled = false\ndevice = ''\n[wifi_network]\nssid = ''\npassword = ''\nwpa = true\n\
                    [gadget]\nenabled = false\npinned = false\n";
        let load = |extra: &str| crate::AppConfig::parse(&format!("{base}{extra}")).unwrap();

        assert_eq!(config_from(load("").split_screen.as_ref()), SplitConfig::default());
        let config = load("[split_screen]\nsplit_mode = 'side'\nsplit_widgets = 'clock,audio'\n");
        assert_eq!(config_from(config.split_screen.as_ref()), side());
        let config = load("[split_screen]\nsplit_mode = true\n");
        assert_eq!(config_from(config.split_screen.as_ref()), SplitConfig::default());
    }

    #[test]
    fn config_reads_the_left_side_and_an_optional_strip() {
        let config = parsed("split_mode = 'left'\nsplit_widgets = 'clock'\nsplit_strip = 216");
        assert_eq!((config.mode, config.strip), (SplitMode::Left, Some(216)));
        assert_eq!(parsed("split_mode = 'side'\nsplit_widgets = 'clock'").strip, None);
        for bad in ["-2", "'216'", "4294967296"] {
            let body = format!("split_mode = 'side'\nsplit_widgets = 'clock'\nsplit_strip = {bad}");
            assert_eq!(parsed(&body), SplitConfig::default(), "{bad}");
        }
    }

    #[test]
    fn video_size_shrinks_only_for_a_supported_split() {
        let size = |config, w, h| SplitScreenRuntime::new(config, w, h).carplay_video_size();
        for (w, h, side_size, bottom_size) in [
            (320, 240, (320, 240), (320, 240)),
            (800, 480, (600, 480), (800, 360)),
            (1280, 720, (960, 720), (1280, 540)),
            (1920, 720, (1440, 720), (1920, 540)),
        ] {
            assert_eq!(size(side(), w, h), side_size);
            assert_eq!(size(SplitConfig::parse("bottom", "clock"), w, h), bottom_size);
            assert_eq!(size(SplitConfig::default(), w, h), (w, h));
        }
        // Off and unsupported displays keep even odd raw dimensions.
        assert_eq!(size(SplitConfig::default(), 801, 481), (801, 481));
        assert_eq!(size(side(), 801, 481), (801, 481));
    }

    #[test]
    fn touch_goes_to_carplay_or_the_widget_caller() {
        let mut runtime = SplitScreenRuntime::new(side(), 800, 480);
        let mut sent = Vec::new();
        let mut sink = |x, y, pressed| sent.push((x, y, pressed));

        assert_eq!(runtime.touch(10, 20, true, &mut sink), None);
        // A drag into the strip stays with CarPlay and clamps to its edge.
        assert_eq!(runtime.touch(700, 30, true, &mut sink), None);
        assert_eq!(runtime.touch(700, 30, false, &mut sink), None);
        assert_eq!(
            runtime.touch(610, 250, true, &mut sink),
            Some(Touch::Widget {
                id: WidgetId::Audio,
                x: 10,
                y: 10,
                pressed: true,
                cancelled: false
            })
        );
        assert_eq!(sent, [(10, 20, true), (599, 30, true), (599, 30, false)]);
    }

    #[test]
    fn relayout_fault_and_config_changes_release_held_contacts_once() {
        let mut runtime = SplitScreenRuntime::new(side(), 800, 480);
        let mut sent = Vec::new();
        let mut sink = |x, y, pressed| sent.push((x, y, pressed));
        macro_rules! released_by {
            ($change:expr) => {{
                runtime.touch(10, 20, true, &mut sink);
                assert_eq!($change, None);
                // The finger is still down but owns nothing until it lifts.
                runtime.touch(15, 25, true, &mut sink);
                runtime.touch(15, 25, false, &mut sink);
            }};
        }

        released_by!(runtime.set_config(SplitConfig::default(), &mut sink));
        released_by!(runtime.set_config(side(), &mut sink));
        released_by!(runtime.report_fault(&mut sink));
        assert_eq!(runtime.layout().mode(), LayoutMode::Fullscreen);
        assert_eq!(runtime.carplay_video_size(), (800, 480));
        released_by!(runtime.clear_fault(&mut sink));
        released_by!(runtime.set_display(1280, 720, &mut sink));
        assert_eq!(sent, [(10, 20, true), (10, 20, false)].repeat(5));

        let mut unused = |_, _, _| panic!("widget contact reached CarPlay");
        runtime.touch(970, 5, true, &mut unused);
        assert!(matches!(
            runtime.report_fault(&mut unused),
            Some(Touch::Widget {
                pressed: false,
                cancelled: true,
                ..
            })
        ));
    }
}
