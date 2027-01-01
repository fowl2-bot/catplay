//! Single-phone split screen for a dongle: one CarPlay viewport plus one widget strip.
//!
//! Pure integer layout and touch routing; no allocation, rendering or I/O.
//! All coordinates are head-unit display pixels unless stated otherwise, and
//! rectangles are half-open (`x..x + width`).
//!
//! The viewport is never scaled: the caller must negotiate CarPlay video at the
//! size of [`SplitLayout::carplay_rect`]. Split rectangles are even-aligned so
//! they can be copied into NV12 surfaces.
//!
//! Persisted settings are two strings, `split_mode` (`off`, `side` for a strip on
//! the right, `left`, `bottom`) and `split_widgets` (comma-separated widget IDs
//! in priority order), plus an optional `split_strip` thickness in pixels.
//! Anything invalid or unsupported yields [`LayoutMode::Fullscreen`].

use core::fmt;

/// Number of known widget kinds, and so the bound on a widget list.
pub const MAX_WIDGETS: usize = 5;
/// Longest accepted `split_widgets` value in bytes.
pub const MAX_WIDGETS_VALUE_LEN: usize = 128;
/// Largest accepted display width or height.
pub const MAX_DIMENSION: u32 = 8192;
/// Smallest CarPlay viewport a split may produce.
pub const MIN_CARPLAY_WIDTH: u32 = 480;
pub const MIN_CARPLAY_HEIGHT: u32 = 320;
/// Smallest widget cell height in the side strip.
pub const MIN_SIDE_CELL_HEIGHT: u32 = 64;
/// Smallest widget cell width in the bottom strip.
pub const MIN_BOTTOM_CELL_WIDTH: u32 = 120;

// Unless configured, the strip takes a quarter of the split axis, within these
// (minimum, largest default) limits. A configured strip may take up to half the
// axis.
const SIDE_STRIP_WIDTH: (u32, u32) = (160, 480);
const BOTTOM_STRIP_HEIGHT: (u32, u32) = (96, 240);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidgetId {
    Clock,
    Connection,
    Audio,
    Media,
    Network,
}

impl WidgetId {
    pub const ALL: [Self; MAX_WIDGETS] = [Self::Clock, Self::Connection, Self::Audio, Self::Media, Self::Network];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clock => "clock",
            Self::Connection => "connection",
            Self::Audio => "audio",
            Self::Media => "media",
            Self::Network => "network",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.as_str() == value)
    }
}

/// Ordered widget IDs without duplicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WidgetList {
    // Slots at and beyond `len` always hold `Clock`, so derived equality is exact.
    items: [WidgetId; MAX_WIDGETS],
    len: usize,
}

impl Default for WidgetList {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl WidgetList {
    pub const EMPTY: Self = Self {
        items: [WidgetId::Clock; MAX_WIDGETS],
        len: 0,
    };

    /// Append `id` unless it is already present.
    pub fn push(&mut self, id: WidgetId) {
        // Unique IDs cannot exceed MAX_WIDGETS, so a new ID always has a slot.
        if !self.as_slice().contains(&id) {
            self.items[self.len] = id;
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[WidgetId] {
        &self.items[..self.len]
    }

    /// Parse a comma-separated list. Surrounding whitespace and empty entries
    /// are ignored, and the first occurrence of a repeated ID wins.
    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        if value.len() > MAX_WIDGETS_VALUE_LEN {
            return Err(ConfigError::WidgetsTooLong);
        }
        let mut list = Self::EMPTY;
        for token in value
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            list.push(WidgetId::parse(token).ok_or(ConfigError::UnknownWidget)?);
        }
        Ok(list)
    }
}

impl FromIterator<WidgetId> for WidgetList {
    fn from_iter<I: IntoIterator<Item = WidgetId>>(ids: I) -> Self {
        let mut list = Self::EMPTY;
        ids.into_iter().for_each(|id| list.push(id));
        list
    }
}

/// The canonical `split_widgets` value.
impl fmt::Display for WidgetList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, id) in self.as_slice().iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            f.write_str(id.as_str())?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplitMode {
    #[default]
    Off,
    /// Widget strip on the right.
    Side,
    /// Widget strip on the left.
    Left,
    Bottom,
}

impl SplitMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Side => "side",
            Self::Left => "left",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Off, Self::Side, Self::Left, Self::Bottom]
            .into_iter()
            .find(|mode| mode.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    UnknownMode,
    UnknownWidget,
    WidgetsTooLong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SplitConfig {
    pub mode: SplitMode,
    pub widgets: WidgetList,
    /// Strip width (side) or height (bottom) in pixels; `None` for the default.
    pub strip: Option<u32>,
}

/// Allowed strip thickness for one mode on one display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripRange {
    pub min: u32,
    pub max: u32,
    /// Used when [`SplitConfig::strip`] is `None`. Exceeds `max` on a display
    /// too small for the default, which then stays fullscreen.
    pub default: u32,
}

impl StripRange {
    /// `None` for [`SplitMode::Off`] and when no thickness leaves a usable
    /// CarPlay viewport. Only meaningful for even display dimensions.
    pub fn of(mode: SplitMode, width: u32, height: u32) -> Option<Self> {
        let (axis, (min, max_default), carplay) = match mode {
            SplitMode::Off => return None,
            SplitMode::Side | SplitMode::Left => (width, SIDE_STRIP_WIDTH, MIN_CARPLAY_WIDTH),
            SplitMode::Bottom => (height, BOTTOM_STRIP_HEIGHT, MIN_CARPLAY_HEIGHT),
        };
        let default = (axis / 4).clamp(min, max_default) & !1;
        let max = (axis / 2).min(axis.saturating_sub(carplay)) & !1;
        (max >= min).then(|| Self {
            min,
            max,
            default,
        })
    }
}

impl SplitConfig {
    /// Strict parse, for validating a value before saving it.
    pub fn try_parse(split_mode: &str, split_widgets: &str) -> Result<Self, ConfigError> {
        Ok(Self {
            mode: SplitMode::parse(split_mode.trim()).ok_or(ConfigError::UnknownMode)?,
            widgets: WidgetList::parse(split_widgets)?,
            strip: None,
        })
    }

    /// Parse persisted values; any error disables the split.
    pub fn parse(split_mode: &str, split_widgets: &str) -> Self {
        Self::try_parse(split_mode, split_widgets).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SplitRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl SplitRect {
    const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub const fn contains(self, x: u32, y: u32) -> bool {
        x >= self.x && y >= self.y && x - self.x < self.width && y - self.y < self.height
    }

    /// Nearest point inside the rectangle, relative to its origin.
    fn clamp_local(self, x: u32, y: u32) -> (u32, u32) {
        (
            x.saturating_sub(self.x).min(self.width.saturating_sub(1)),
            y.saturating_sub(self.y).min(self.height.saturating_sub(1)),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Fullscreen,
    SideWidgets,
    BottomWidgets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenReason {
    Disabled,
    NoWidgets,
    /// A dimension is zero, odd or above [`MAX_DIMENSION`].
    UnsupportedDisplay,
    /// The viewport or the first widget cell would be below its minimum.
    TooSmall,
    /// The configured strip thickness is odd or outside its limits.
    InvalidStrip,
    /// The caller reported a runtime fault.
    Fault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WidgetRect {
    pub id: WidgetId,
    pub rect: SplitRect,
}

/// Stateless hit-test result, with coordinates relative to the hit rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    CarPlay { x: u32, y: u32 },
    Widget { id: WidgetId, x: u32, y: u32 },
    Outside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitLayout {
    mode: LayoutMode,
    reason: Option<FullscreenReason>,
    carplay: SplitRect,
    strip: SplitRect,
    // Slots at and beyond `widget_count` stay at `NO_WIDGET`.
    widgets: [WidgetRect; MAX_WIDGETS],
    widget_count: usize,
}

const NO_WIDGET: WidgetRect = WidgetRect {
    id: WidgetId::Clock,
    rect: SplitRect::new(0, 0, 0, 0),
};

impl SplitLayout {
    fn fullscreen(width: u32, height: u32, reason: FullscreenReason) -> Self {
        Self {
            mode: LayoutMode::Fullscreen,
            reason: Some(reason),
            carplay: SplitRect::new(0, 0, width, height),
            strip: SplitRect::default(),
            widgets: [NO_WIDGET; MAX_WIDGETS],
            widget_count: 0,
        }
    }

    /// Lay out a `width` x `height` display. If not every configured widget
    /// fits, the ones listed first are kept.
    pub fn compute(config: &SplitConfig, width: u32, height: u32) -> Self {
        use FullscreenReason::{Disabled, InvalidStrip, NoWidgets, TooSmall, UnsupportedDisplay};
        let full = |reason| Self::fullscreen(width, height, reason);
        let side = match config.mode {
            SplitMode::Off => return full(Disabled),
            SplitMode::Side | SplitMode::Left => true,
            SplitMode::Bottom => false,
        };
        if config.widgets.as_slice().is_empty() {
            return full(NoWidgets);
        }
        let supported = |n: u32| n > 0 && n <= MAX_DIMENSION && n & 1 == 0;
        if !supported(width) || !supported(height) {
            return full(UnsupportedDisplay);
        }

        let Some(range) = StripRange::of(config.mode, width, height) else {
            return full(TooSmall);
        };
        let thickness = config.strip.unwrap_or(range.default);
        if config.strip.is_some() && (thickness & 1 != 0 || !(range.min..=range.max).contains(&thickness)) {
            return full(InvalidStrip);
        }
        let (carplay, strip, cell_axis, min_cell) = if side {
            let w = width - thickness;
            let (carplay_x, strip_x) = if config.mode == SplitMode::Left { (thickness, 0) } else { (0, w) };
            let strip = SplitRect::new(strip_x, 0, thickness, height);
            (SplitRect::new(carplay_x, 0, w, height), strip, height, MIN_SIDE_CELL_HEIGHT)
        } else {
            let h = height - thickness;
            let strip = SplitRect::new(0, h, width, thickness);
            (SplitRect::new(0, 0, width, h), strip, width, MIN_BOTTOM_CELL_WIDTH)
        };
        let count = config
            .widgets
            .as_slice()
            .len()
            .min((cell_axis / min_cell) as usize);
        if carplay.width < MIN_CARPLAY_WIDTH || carplay.height < MIN_CARPLAY_HEIGHT || count == 0 {
            return full(TooSmall);
        }

        // Even cell boundaries; the last one lands exactly on the strip end.
        let edge = |i: usize| (cell_axis * i as u32 / count as u32) & !1;
        let mut widgets = [NO_WIDGET; MAX_WIDGETS];
        for (i, (slot, &id)) in widgets
            .iter_mut()
            .zip(config.widgets.as_slice())
            .take(count)
            .enumerate()
        {
            let (start, len) = (edge(i), edge(i + 1) - edge(i));
            let rect = if side {
                SplitRect::new(strip.x, start, strip.width, len)
            } else {
                SplitRect::new(start, strip.y, len, strip.height)
            };
            *slot = WidgetRect { id, rect };
        }
        Self {
            mode: if side { LayoutMode::SideWidgets } else { LayoutMode::BottomWidgets },
            reason: None,
            carplay,
            strip,
            widgets,
            widget_count: count,
        }
    }

    pub fn mode(&self) -> LayoutMode {
        self.mode
    }

    /// `Some` exactly when the mode is [`LayoutMode::Fullscreen`].
    pub fn fullscreen_reason(&self) -> Option<FullscreenReason> {
        self.reason
    }

    /// The viewport to negotiate CarPlay video at.
    ///
    /// In [`LayoutMode::Fullscreen`] this is the display size exactly as given,
    /// so it may be odd, zero or above [`MAX_DIMENSION`]. Only split
    /// rectangles are guaranteed even-aligned for NV12.
    pub fn carplay_rect(&self) -> SplitRect {
        self.carplay
    }

    /// The whole widget strip, for compositing it as one surface.
    pub fn strip_rect(&self) -> Option<SplitRect> {
        (self.mode != LayoutMode::Fullscreen).then_some(self.strip)
    }

    pub fn widget_rects(&self) -> &[WidgetRect] {
        &self.widgets[..self.widget_count]
    }

    fn widget_rect(&self, id: WidgetId) -> Option<SplitRect> {
        self.widget_rects()
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.rect)
    }

    pub fn hit(&self, x: u32, y: u32) -> Hit {
        if self.carplay.contains(x, y) {
            let (x, y) = self.carplay.clamp_local(x, y);
            return Hit::CarPlay { x, y };
        }
        match self.widget_rects().iter().find(|w| w.rect.contains(x, y)) {
            Some(w) => Hit::Widget {
                id: w.id,
                x: x - w.rect.x,
                y: y - w.rect.y,
            },
            None => Hit::Outside,
        }
    }
}

/// A routed single-touch sample. `x` and `y` are relative to the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touch {
    CarPlay {
        x: u32,
        y: u32,
        pressed: bool,
    },
    Widget {
        id: WidgetId,
        x: u32,
        y: u32,
        pressed: bool,
        /// The layout changed under the finger: release without activating.
        cancelled: bool,
    },
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contact {
    Up,
    /// Finger down with no target; ignored until it lifts.
    Dead,
    CarPlay {
        x: u32,
        y: u32,
    },
    Widget {
        id: WidgetId,
        x: u32,
        y: u32,
    },
}

/// Layout state plus ownership of the current touch contact.
///
/// A contact belongs to whatever it first landed on until it lifts; dragging
/// past that rectangle clamps to its edge. Methods that change the layout return
/// the release the caller must deliver if the held contact's own rectangle
/// moved or disappeared.
#[derive(Debug, Clone)]
pub struct SplitScreen {
    config: SplitConfig,
    width: u32,
    height: u32,
    faulted: bool,
    layout: SplitLayout,
    contact: Contact,
}

impl SplitScreen {
    pub fn new(config: SplitConfig, width: u32, height: u32) -> Self {
        Self {
            config,
            width,
            height,
            faulted: false,
            layout: SplitLayout::compute(&config, width, height),
            contact: Contact::Up,
        }
    }

    pub fn config(&self) -> &SplitConfig {
        &self.config
    }

    pub fn layout(&self) -> &SplitLayout {
        &self.layout
    }

    #[must_use = "a returned release must be delivered"]
    pub fn set_config(&mut self, config: SplitConfig) -> Option<Touch> {
        self.config = config;
        self.relayout()
    }

    #[must_use = "a returned release must be delivered"]
    pub fn set_display(&mut self, width: u32, height: u32) -> Option<Touch> {
        (self.width, self.height) = (width, height);
        self.relayout()
    }

    /// Force fullscreen until [`Self::clear_fault`], for example after a
    /// compositor or widget renderer error.
    #[must_use = "a returned release must be delivered"]
    pub fn report_fault(&mut self) -> Option<Touch> {
        self.faulted = true;
        self.relayout()
    }

    #[must_use = "a returned release must be delivered"]
    pub fn clear_fault(&mut self) -> Option<Touch> {
        self.faulted = false;
        self.relayout()
    }

    fn relayout(&mut self) -> Option<Touch> {
        let next = if self.faulted {
            SplitLayout::fullscreen(self.width, self.height, FullscreenReason::Fault)
        } else {
            SplitLayout::compute(&self.config, self.width, self.height)
        };
        let previous = core::mem::replace(&mut self.layout, next);
        // Only a change to the rectangle that owns the contact ends it, so
        // reconfiguring widgets does not lift a finger off an unmoved viewport.
        let release = match self.contact {
            Contact::CarPlay { x, y } if previous.carplay != self.layout.carplay => Touch::CarPlay { x, y, pressed: false },
            Contact::Widget { id, x, y } if previous.widget_rect(id) != self.layout.widget_rect(id) => Touch::Widget {
                id,
                x,
                y,
                pressed: false,
                cancelled: true,
            },
            _ => return None,
        };
        self.contact = Contact::Dead;
        Some(release)
    }

    /// Route one sample of the head unit's single touch contact.
    pub fn touch(&mut self, x: u32, y: u32, pressed: bool) -> Touch {
        let (next, routed) = match self.contact {
            Contact::Up if !pressed => (Contact::Up, Touch::Ignored),
            Contact::Up => match self.layout.hit(x, y) {
                Hit::CarPlay { x, y } => (Contact::CarPlay { x, y }, Touch::CarPlay { x, y, pressed }),
                Hit::Widget { id, x, y } => (
                    Contact::Widget { id, x, y },
                    Touch::Widget {
                        id,
                        x,
                        y,
                        pressed,
                        cancelled: false,
                    },
                ),
                Hit::Outside => (Contact::Dead, Touch::Ignored),
            },
            Contact::Dead => (Contact::Dead, Touch::Ignored),
            Contact::CarPlay { .. } => {
                let (x, y) = self.layout.carplay.clamp_local(x, y);
                (Contact::CarPlay { x, y }, Touch::CarPlay { x, y, pressed })
            }
            Contact::Widget { id, .. } => match self.layout.widget_rects().iter().find(|w| w.id == id) {
                Some(w) => {
                    let (x, y) = w.rect.clamp_local(x, y);
                    (
                        Contact::Widget { id, x, y },
                        Touch::Widget {
                            id,
                            x,
                            y,
                            pressed,
                            cancelled: false,
                        },
                    )
                }
                None => (Contact::Dead, Touch::Ignored),
            },
        };
        self.contact = if pressed { next } else { Contact::Up };
        routed
    }
}
