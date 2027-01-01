// On-screen split layout designer: rotary/touch routing around the pure
// `LayoutDesigner`, with the same "only act on what was shown" rule as the
// other dashboard screens. No video, protocol or storage effects.
use super::{layout::Rect, menu::Input};
use catplay_fb::{
    layout_designer::{Action, LayoutDesigner, Outcome, Preset},
    split_screen::{SplitConfig, SplitLayout},
};
use std::time::Instant;

const fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
    Rect { x, y, w, h }
}
pub const HEADER: Rect = rect(60, 20, 420, 95);
pub const NOTICE: Rect = rect(500, 20, 440, 95);
/// Area the display miniature is fitted into.
pub const PREVIEW: Rect = rect(60, 130, 880, 460);
pub const SUMMARY: Rect = rect(60, 605, 880, 80);

const fn preset_button(i: u16) -> Rect {
    rect(60 + i * 222, 700, 214, 135)
}
const fn action_button(i: u16) -> Rect {
    rect(60 + i * 148, 850, 140, 135)
}

/// Every button, in knob order.
pub const BUTTONS: [(Rect, &str, Action); 10] = [
    (preset_button(0), "Fullscreen", Action::Preset(Preset::Fullscreen)),
    (preset_button(1), "Widgets right", Action::Preset(Preset::WidgetsRight)),
    (preset_button(2), "Widgets left", Action::Preset(Preset::WidgetsLeft)),
    (preset_button(3), "Bottom strip", Action::Preset(Preset::BottomStrip)),
    (action_button(0), "Smaller", Action::Shrink),
    (action_button(1), "Bigger", Action::Grow),
    (action_button(2), "Swap", Action::SwapSide),
    (action_button(3), "Reset", Action::Reset),
    (action_button(4), "Cancel", Action::Cancel),
    (action_button(5), "Apply", Action::Apply),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignerView {
    pub display: (u32, u32),
    pub preset: Preset,
    pub layout: SplitLayout,
    /// Parallel to [`BUTTONS`]; a disabled button cannot be focused or pressed.
    pub enabled: [bool; BUTTONS.len()],
    pub focus: usize,
}

#[derive(Clone, Copy)]
pub struct Designer {
    state: LayoutDesigner,
    focus: usize,
    pressed: Option<usize>,
    visible: Option<DesignerView>,
    since: Option<Instant>,
    shown_since: Option<Instant>,
}

impl Designer {
    pub fn new(saved: SplitConfig, width: u32, height: u32) -> Self {
        let state = LayoutDesigner::new(saved, width, height);
        Self {
            state,
            focus: Preset::ALL.iter().position(|p| *p == state.preset()).unwrap_or(0),
            pressed: None,
            visible: None,
            since: None,
            shown_since: None,
        }
    }

    pub fn view(&self) -> DesignerView {
        DesignerView {
            display: self.state.display(),
            preset: self.state.preset(),
            layout: self.state.layout(),
            enabled: BUTTONS.map(|(_, _, action)| self.state.available(action)),
            focus: self.focus,
        }
    }

    pub fn presented(&mut self, view: &DesignerView, now: Instant) {
        if self.view() != *view {
            return;
        }
        self.shown_since.get_or_insert(now);
        if self.visible != Some(*view) {
            self.since = Some(now);
        }
        self.visible = Some(*view);
    }

    /// `Some` when the designer is finished: `Applied` or `Cancelled`.
    pub fn input(&mut self, input: Input, t: Instant) -> Option<Outcome> {
        let desired = self.view();
        let current = self.visible == Some(desired) && self.since.is_some_and(|s| t >= s);
        let shown = self.shown_since.is_some_and(|s| t >= s);
        let hit = |x, y| {
            BUTTONS
                .iter()
                .position(|(bounds, ..)| bounds.contains(x, y))
                .filter(|&i| desired.enabled[i])
        };
        let mut chosen = None;
        match input {
            Input::Next | Input::Previous if shown => {
                self.pressed = None;
                let n = BUTTONS.len();
                let step = if input == Input::Next { 1 } else { n - 1 };
                // Apply and Cancel are always enabled, so this terminates.
                loop {
                    self.focus = (self.focus + step) % n;
                    if desired.enabled[self.focus] {
                        break;
                    }
                }
            }
            Input::Select if current => {
                self.pressed = None;
                chosen = desired.enabled[self.focus].then_some(self.focus);
            }
            Input::Back | Input::Home if shown => return Some(Outcome::Cancelled),
            Input::Down(x, y) if shown => self.pressed = hit(x, y),
            Input::Move(x, y) => {
                if self.pressed != hit(x, y) {
                    self.pressed = None;
                }
            }
            Input::Up(x, y) => {
                let pressed = self.pressed.take();
                if current && pressed == hit(x, y) {
                    chosen = pressed;
                }
            }
            _ => self.pressed = None,
        }
        let index = chosen?;
        self.focus = index;
        match self.state.act(BUTTONS[index].2) {
            Outcome::Editing => {
                // A button that just ran out hands focus to Apply.
                if !self.state.available(BUTTONS[index].2) && !matches!(BUTTONS[index].2, Action::Preset(_)) {
                    self.focus = BUTTONS.len() - 1;
                }
                None
            }
            done => Some(done),
        }
    }
}
