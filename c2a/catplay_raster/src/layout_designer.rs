//! Pure state machine for the on-screen split layout designer.
//!
//! It edits a draft [`SplitConfig`] against one display. The saved config only
//! changes when [`Action::Apply`] hands a validated draft back to the caller;
//! dropping the designer or [`Action::Cancel`] leaves it untouched. No I/O.

use crate::split_screen::{LayoutMode, SplitConfig, SplitLayout, SplitMode, StripRange, WidgetId, WidgetList};

/// Change in strip thickness per resize, in pixels. Even, so NV12 safe.
pub const RESIZE_STEP: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Fullscreen,
    /// CarPlay sits on the left, nearer a left-hand-drive driver.
    WidgetsRight,
    /// CarPlay sits on the right, nearer a right-hand-drive driver.
    WidgetsLeft,
    BottomStrip,
}

impl Preset {
    pub const ALL: [Self; 4] = [Self::Fullscreen, Self::WidgetsRight, Self::WidgetsLeft, Self::BottomStrip];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Fullscreen => "Fullscreen",
            Self::WidgetsRight => "Widgets right",
            Self::WidgetsLeft => "Widgets left",
            Self::BottomStrip => "Bottom strip",
        }
    }

    pub const fn mode(self) -> SplitMode {
        match self {
            Self::Fullscreen => SplitMode::Off,
            Self::WidgetsRight => SplitMode::Side,
            Self::WidgetsLeft => SplitMode::Left,
            Self::BottomStrip => SplitMode::Bottom,
        }
    }

    pub const fn of(mode: SplitMode) -> Self {
        match mode {
            SplitMode::Off => Self::Fullscreen,
            SplitMode::Side => Self::WidgetsRight,
            SplitMode::Left => Self::WidgetsLeft,
            SplitMode::Bottom => Self::BottomStrip,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Preset(Preset),
    /// Give CarPlay more of the display (thinner strip).
    Grow,
    /// Give CarPlay less of the display (wider strip).
    Shrink,
    /// Move the strip: right, then left, then bottom.
    SwapSide,
    /// Return the draft to the saved config.
    Reset,
    Apply,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Editing,
    /// The validated config to save.
    Applied(SplitConfig),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutDesigner {
    saved: SplitConfig,
    draft: SplitConfig,
    width: u32,
    height: u32,
}

impl LayoutDesigner {
    /// A saved config that does not fit this display opens as fullscreen.
    pub fn new(saved: SplitConfig, width: u32, height: u32) -> Self {
        let mut designer = Self {
            saved,
            draft: saved,
            width,
            height,
        };
        designer.draft = designer.usable(saved);
        designer
    }

    pub fn display(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn preset(&self) -> Preset {
        Preset::of(self.draft.mode)
    }

    pub fn layout(&self) -> SplitLayout {
        SplitLayout::compute(&self.draft, self.width, self.height)
    }

    /// Whether [`Self::act`] would change anything or finish the session.
    pub fn available(&self, action: Action) -> bool {
        match action {
            Action::Apply | Action::Cancel => true,
            _ => {
                let mut next = *self;
                next.act(action);
                next.draft != self.draft
            }
        }
    }

    pub fn act(&mut self, action: Action) -> Outcome {
        match action {
            Action::Preset(preset) => {
                if preset != self.preset() {
                    self.switch(preset.mode(), None);
                }
            }
            Action::Grow => self.resize(false),
            Action::Shrink => self.resize(true),
            Action::SwapSide => {
                let (mode, strip) = match self.draft.mode {
                    SplitMode::Off => return Outcome::Editing,
                    // Left and right share an axis, so the size carries over.
                    SplitMode::Side => (SplitMode::Left, self.draft.strip),
                    SplitMode::Left => (SplitMode::Bottom, None),
                    SplitMode::Bottom => (SplitMode::Side, None),
                };
                self.switch(mode, strip);
            }
            Action::Reset => self.draft = self.usable(self.saved),
            // Every draft is usable by construction.
            Action::Apply => return Outcome::Applied(self.draft),
            Action::Cancel => return Outcome::Cancelled,
        }
        Outcome::Editing
    }

    fn usable(&self, config: SplitConfig) -> SplitConfig {
        let fits = SplitLayout::compute(&config, self.width, self.height).mode() != LayoutMode::Fullscreen;
        if fits || config.mode == SplitMode::Off {
            config
        } else {
            SplitConfig {
                mode: SplitMode::Off,
                strip: None,
                ..config
            }
        }
    }

    /// Takes the new mode only if it produces a layout on this display.
    fn switch(&mut self, mode: SplitMode, strip: Option<u32>) {
        let mut widgets = self.draft.widgets;
        if widgets == WidgetList::EMPTY && mode != SplitMode::Off {
            widgets = WidgetId::ALL.into_iter().collect();
        }
        let next = SplitConfig { mode, widgets, strip };
        if self.usable(next) == next {
            self.draft = next;
        }
    }

    fn resize(&mut self, wider: bool) {
        let Some(range) = StripRange::of(self.draft.mode, self.width, self.height) else {
            return;
        };
        let now = self.draft.strip.unwrap_or(range.default);
        let next = if wider {
            now.saturating_add(RESIZE_STEP)
        } else {
            now.saturating_sub(RESIZE_STEP)
        }
        .clamp(range.min, range.max);
        if next != now {
            self.switch(self.draft.mode, Some(next));
        }
    }
}
