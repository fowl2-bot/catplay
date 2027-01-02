//! Paged split-screen widget strip layout and navigation.
//!
//! Pure integer state; no allocation, rendering or I/O. Rectangles are
//! half-open (`x..x + width`, `y..y + height`) and always stay inside the
//! strip rectangle, so they never overlap the CarPlay viewport.
//!
//! A strip shows as many readable cards as fit on one page. When the widget
//! list needs more than one page, a compact control band at the end of the
//! strip holds the previous button, a page indicator and the next button.
//! The strip can be driven either by touch (`hit_test`, `next_page`,
//! `prev_page`) or by a rotary encoder (`focus_next`, `focus_prev`).

use crate::split_screen::{SplitMode, SplitRect};

/// Number of supported widget kinds, and so the bound on a strip's widgets.
pub const MAX_WIDGET_KINDS: usize = 9;
/// Largest number of cards shown on one page.
pub const MAX_CARDS_PER_PAGE: usize = 5;
/// Minimum readable card height in a side or left strip.
pub const MIN_SIDE_CARD_HEIGHT: u32 = 160;
/// Minimum readable card width (the strip thickness) in a side or left strip.
pub const MIN_SIDE_CARD_WIDTH: u32 = 96;
/// Minimum readable card width in a bottom strip.
pub const MIN_BOTTOM_CARD_WIDTH: u32 = 240;
/// Minimum readable card height (the strip thickness) in a bottom strip.
pub const MIN_BOTTOM_CARD_HEIGHT: u32 = 64;
/// Space reserved along the strip axis for paging controls when `page_count > 1`.
pub const PAGE_CONTROL_EXTENT: u32 = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidgetKind {
    Clock,
    Link,
    Audio,
    Media,
    Network,
    Call,
    Route,
    Battery,
    Vehicle,
}

impl WidgetKind {
    pub const ALL: [Self; MAX_WIDGET_KINDS] = [
        Self::Clock,
        Self::Link,
        Self::Audio,
        Self::Media,
        Self::Network,
        Self::Call,
        Self::Route,
        Self::Battery,
        Self::Vehicle,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clock => "clock",
            Self::Link => "link",
            Self::Audio => "audio",
            Self::Media => "media",
            Self::Network => "network",
            Self::Call => "call",
            Self::Route => "route",
            Self::Battery => "battery",
            Self::Vehicle => "vehicle",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        // Saved `[split_screen]` configs name this widget "connection".
        if value == "connection" {
            return Some(Self::Link);
        }
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardRect {
    pub kind: WidgetKind,
    pub rect: SplitRect,
}

const NO_CARD: CardRect = CardRect {
    kind: WidgetKind::Clock,
    rect: SplitRect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    },
};

/// Result of hit-testing one strip coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripHit {
    Card(WidgetKind),
    PrevPage,
    NextPage,
    Outside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Controls {
    prev: SplitRect,
    indicator: SplitRect,
    next: SplitRect,
}

/// Bounded paged widget strip for side, left and bottom split modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidgetStripPager {
    mode: SplitMode,
    strip: SplitRect,
    // Slots at and beyond `widget_count` stay `WidgetKind::Clock`.
    widgets: [WidgetKind; MAX_WIDGET_KINDS],
    widget_count: usize,
    cards_per_page: usize,
    page_count: usize,
    page: usize,
    focus: Option<usize>,
    controls: Option<Controls>,
    cards: [CardRect; MAX_CARDS_PER_PAGE],
    card_count: usize,
}

impl WidgetStripPager {
    /// Build a pager for `strip` in `mode`. At most [`MAX_WIDGET_KINDS`]
    /// distinct widgets are kept, in order; duplicates are ignored.
    pub fn new(mode: SplitMode, strip: SplitRect, widgets: &[WidgetKind]) -> Self {
        let mut pager = Self {
            mode,
            strip,
            widgets: [WidgetKind::Clock; MAX_WIDGET_KINDS],
            widget_count: 0,
            cards_per_page: 0,
            page_count: 0,
            page: 0,
            focus: None,
            controls: None,
            cards: [NO_CARD; MAX_CARDS_PER_PAGE],
            card_count: 0,
        };
        for &kind in widgets {
            if pager.widget_count == MAX_WIDGET_KINDS {
                break;
            }
            if pager.widgets[..pager.widget_count].contains(&kind) {
                continue;
            }
            pager.widgets[pager.widget_count] = kind;
            pager.widget_count += 1;
        }
        pager.relayout();
        pager
    }

    pub fn mode(&self) -> SplitMode {
        self.mode
    }

    pub fn strip_rect(&self) -> SplitRect {
        self.strip
    }

    pub fn widgets(&self) -> &[WidgetKind] {
        &self.widgets[..self.widget_count]
    }

    /// Cards shown on a full page for this strip rectangle.
    pub fn cards_per_page(&self) -> usize {
        self.cards_per_page
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn current_page(&self) -> usize {
        self.page
    }

    /// Card rectangles on the current page, in widget order.
    pub fn card_rects(&self) -> &[CardRect] {
        &self.cards[..self.card_count]
    }

    /// `Some` only when paging controls are shown (`page_count > 1`).
    pub fn prev_button_rect(&self) -> Option<SplitRect> {
        self.controls.map(|controls| controls.prev)
    }

    /// `Some` only when paging controls are shown (`page_count > 1`).
    pub fn next_button_rect(&self) -> Option<SplitRect> {
        self.controls.map(|controls| controls.next)
    }

    /// Non-interactive page indicator area between the paging buttons.
    pub fn indicator_rect(&self) -> Option<SplitRect> {
        self.controls.map(|controls| controls.indicator)
    }

    /// Currently selected widget, if the strip has any visible cards.
    pub fn focused(&self) -> Option<WidgetKind> {
        self.focused_index().map(|index| self.widgets[index])
    }

    /// Index into [`Self::widgets`] of the selected widget.
    pub fn focused_index(&self) -> Option<usize> {
        self.focus.filter(|&index| index < self.widget_count)
    }

    /// Rectangle of the selected card on the current page.
    pub fn focused_rect(&self) -> Option<SplitRect> {
        let index = self.focus?;
        if index >= self.widget_count || self.cards_per_page == 0 {
            return None;
        }
        let page_start = self.page.checked_mul(self.cards_per_page)?;
        let local = index.checked_sub(page_start)?;
        (local < self.card_count).then(|| self.cards[local].rect)
    }

    /// Advance one page, wrapping from the last page to the first.
    pub fn next_page(&mut self) -> usize {
        if self.page_count <= 1 {
            return self.page;
        }
        let next = (self.page + 1) % self.page_count;
        self.set_page(next)
    }

    /// Go back one page, wrapping from the first page to the last.
    pub fn prev_page(&mut self) -> usize {
        if self.page_count <= 1 {
            return self.page;
        }
        let prev = if self.page == 0 { self.page_count - 1 } else { self.page - 1 };
        self.set_page(prev)
    }

    /// Select a page, clamping to the available range. The focus moves to the
    /// first card of a newly selected page.
    pub fn set_page(&mut self, page: usize) -> usize {
        if self.page_count == 0 {
            self.page = 0;
            self.focus = None;
            return 0;
        }
        let target = page.min(self.page_count - 1);
        if target != self.page {
            self.page = target;
            self.focus = Some(target * self.cards_per_page);
            self.rebuild_cards();
        }
        self.page
    }

    /// Move rotary focus to the next widget, advancing the page as needed and
    /// wrapping from the last widget back to the first.
    pub fn focus_next(&mut self) -> Option<WidgetKind> {
        self.move_focus(true)
    }

    /// Move rotary focus to the previous widget, retreating the page as needed
    /// and wrapping from the first widget back to the last.
    pub fn focus_prev(&mut self) -> Option<WidgetKind> {
        self.move_focus(false)
    }

    /// Route an absolute display coordinate. `x` and `y` are in the same
    /// display coordinate space as [`Self::strip_rect`] and the card/control
    /// rectangles, not strip-local offsets. Anything outside the strip,
    /// including the CarPlay viewport, is [`StripHit::Outside`].
    pub fn hit_test(&self, x: u32, y: u32) -> StripHit {
        if !self.strip.contains(x, y) {
            return StripHit::Outside;
        }
        if let Some(controls) = self.controls {
            if controls.prev.contains(x, y) {
                return StripHit::PrevPage;
            }
            if controls.next.contains(x, y) {
                return StripHit::NextPage;
            }
        }
        for card in self.card_rects() {
            if card.rect.contains(x, y) {
                return StripHit::Card(card.kind);
            }
        }
        StripHit::Outside
    }

    fn relayout(&mut self) {
        self.cards_per_page = 0;
        self.page_count = 0;
        self.page = 0;
        self.focus = None;
        self.controls = None;
        self.cards = [NO_CARD; MAX_CARDS_PER_PAGE];
        self.card_count = 0;
        if self.widget_count == 0 {
            return;
        }
        let vertical = match self.mode {
            SplitMode::Off => return,
            SplitMode::Side | SplitMode::Left => true,
            SplitMode::Bottom => false,
        };
        let (length, thickness, min_length, min_thickness) = if vertical {
            (self.strip.height, self.strip.width, MIN_SIDE_CARD_HEIGHT, MIN_SIDE_CARD_WIDTH)
        } else {
            (self.strip.width, self.strip.height, MIN_BOTTOM_CARD_WIDTH, MIN_BOTTOM_CARD_HEIGHT)
        };
        if thickness < min_thickness || length < min_length {
            return;
        }
        let max_cards = MAX_CARDS_PER_PAGE as u32;
        let raw_capacity = (length / min_length).min(max_cards) as usize;
        let (cards_per_page, controls) = if self.widget_count > raw_capacity {
            // Paging is needed, so keep room for prev / indicator / next.
            let available = length.saturating_sub(PAGE_CONTROL_EXTENT);
            let capacity = (available / min_length).min(max_cards) as usize;
            if capacity == 0 {
                return;
            }
            (capacity, Some(controls_for(vertical, self.strip)))
        } else {
            (raw_capacity, None)
        };
        self.cards_per_page = cards_per_page;
        self.page_count = self.widget_count.div_ceil(cards_per_page);
        self.page = 0;
        self.focus = Some(0);
        self.controls = controls;
        self.rebuild_cards();
    }

    fn rebuild_cards(&mut self) {
        self.cards = [NO_CARD; MAX_CARDS_PER_PAGE];
        self.card_count = 0;
        if self.page_count == 0 || self.cards_per_page == 0 {
            return;
        }
        let start_index = self.page.saturating_mul(self.cards_per_page);
        if start_index >= self.widget_count {
            return;
        }
        let end_index = start_index
            .saturating_add(self.cards_per_page)
            .min(self.widget_count);
        let count = end_index - start_index;
        let vertical = matches!(self.mode, SplitMode::Side | SplitMode::Left);
        let strip = self.strip;
        let reserved = if self.controls.is_some() { PAGE_CONTROL_EXTENT } else { 0 };
        let (area_start, area_length) = if vertical {
            (strip.y, strip.height.saturating_sub(reserved))
        } else {
            (strip.x, strip.width.saturating_sub(reserved))
        };
        for i in 0..count {
            let start = area_start.saturating_add(span_offset(area_length, i, count));
            let end = area_start.saturating_add(span_offset(area_length, i + 1, count));
            let length = end.saturating_sub(start);
            let rect = if vertical {
                SplitRect {
                    x: strip.x,
                    y: start,
                    width: strip.width,
                    height: length,
                }
            } else {
                SplitRect {
                    x: start,
                    y: strip.y,
                    width: length,
                    height: strip.height,
                }
            };
            self.cards[i] = CardRect {
                kind: self.widgets[start_index + i],
                rect,
            };
            self.card_count += 1;
        }
    }

    fn move_focus(&mut self, forward: bool) -> Option<WidgetKind> {
        if self.widget_count == 0 || self.cards_per_page == 0 || self.page_count == 0 {
            return None;
        }
        let current = self.focus.unwrap_or(0);
        let next = if forward {
            (current + 1) % self.widget_count
        } else {
            (current + self.widget_count - 1) % self.widget_count
        };
        self.focus = Some(next);
        let page = next / self.cards_per_page;
        if page != self.page {
            self.page = page;
            self.rebuild_cards();
        }
        Some(self.widgets[next])
    }
}

fn span_offset(length: u32, index: usize, count: usize) -> u32 {
    if count == 0 {
        return 0;
    }
    ((u64::from(length) * index as u64) / count as u64) as u32
}

fn controls_for(vertical: bool, strip: SplitRect) -> Controls {
    if vertical {
        let height = PAGE_CONTROL_EXTENT.min(strip.height);
        let y = strip.y.saturating_add(strip.height.saturating_sub(height));
        let width = strip.width;
        let edge0 = strip.x;
        let edge1 = strip.x.saturating_add(span_offset(width, 1, 3));
        let edge2 = strip.x.saturating_add(span_offset(width, 2, 3));
        let edge3 = strip.x.saturating_add(width);
        Controls {
            prev: SplitRect {
                x: edge0,
                y,
                width: edge1.saturating_sub(edge0),
                height,
            },
            indicator: SplitRect {
                x: edge1,
                y,
                width: edge2.saturating_sub(edge1),
                height,
            },
            next: SplitRect {
                x: edge2,
                y,
                width: edge3.saturating_sub(edge2),
                height,
            },
        }
    } else {
        let width = PAGE_CONTROL_EXTENT.min(strip.width);
        let x = strip.x.saturating_add(strip.width.saturating_sub(width));
        let height = strip.height;
        let edge0 = strip.y;
        let edge1 = strip.y.saturating_add(span_offset(height, 1, 3));
        let edge2 = strip.y.saturating_add(span_offset(height, 2, 3));
        let edge3 = strip.y.saturating_add(height);
        Controls {
            prev: SplitRect {
                x,
                y: edge0,
                width,
                height: edge1.saturating_sub(edge0),
            },
            indicator: SplitRect {
                x,
                y: edge1,
                width,
                height: edge2.saturating_sub(edge1),
            },
            next: SplitRect {
                x,
                y: edge2,
                width,
                height: edge3.saturating_sub(edge2),
            },
        }
    }
}
