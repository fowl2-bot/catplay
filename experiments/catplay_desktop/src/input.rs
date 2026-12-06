//! Discrete desktop head-unit controls. Reports are pulses, never held across
//! focus or projection changes; text input and system-wide hooks are excluded.
use catplay_hid::{KnobReport, MediaButton, MediaButtonsReport};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Select,
    Home,
    Back,
    Move(i8, i8),
    Rotate(i8),
    Media(MediaButton),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulse {
    Knob([u8; 4], [u8; 4]),
    Media([u8; 1], [u8; 1]),
}

impl Action {
    /// Held-key repeat is only safe for continuous navigation/rotary actions.
    /// One-shot actions (select/home/back/media) must not repeat on key hold.
    pub fn repeatable(self) -> bool {
        matches!(self, Self::Move(_, _) | Self::Rotate(_))
    }

    pub fn pulse(self) -> Pulse {
        let neutral = KnobReport::new(false, false, false, 0, 0, 0).to_bytes();
        let report = match self {
            Self::Select => KnobReport::new(true, false, false, 0, 0, 0),
            Self::Home => KnobReport::new(false, true, false, 0, 0, 0),
            Self::Back => KnobReport::new(false, false, true, 0, 0, 0),
            Self::Move(x, y) => KnobReport::new(false, false, false, x.max(-127), y.max(-127), 0),
            Self::Rotate(wheel) => KnobReport::new(false, false, false, 0, 0, wheel.max(-127)),
            Self::Media(button) => {
                return Pulse::Media(
                    MediaButtonsReport::new(button).to_bytes(),
                    MediaButtonsReport::new(MediaButton::None).to_bytes(),
                );
            }
        };
        Pulse::Knob(report.to_bytes(), neutral)
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "select" => Self::Select,
            "home" => Self::Home,
            "back" => Self::Back,
            "left" => Self::Move(-127, 0),
            "right" => Self::Move(127, 0),
            "up" => Self::Move(0, -127),
            "down" => Self::Move(0, 127),
            "rotate-left" => Self::Rotate(-1),
            "rotate-right" => Self::Rotate(1),
            "play-pause" => Self::Media(MediaButton::PlayPause),
            "play" => Self::Media(MediaButton::Play),
            "pause" => Self::Media(MediaButton::Pause),
            "next" => Self::Media(MediaButton::NextTrack),
            "previous" => Self::Media(MediaButton::PrevTrack),
            _ => return None,
        })
    }
}

const DEFAULT: &str = "Left=left,Right=right,Up=up,Down=down,Enter=select,Home=home,Backspace=back,PageUp=rotate-right,PageDown=rotate-left,Space=play-pause,F7=previous,F8=play-pause,F9=next";

#[derive(Debug, Clone)]
pub struct Keymap(BTreeMap<String, Action>);
impl Default for Keymap {
    fn default() -> Self {
        Self::parse(DEFAULT).expect("valid default keymap")
    }
}
impl Keymap {
    /// A complete replacement map; empty disables keyboard controls.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        for pair in spec.split(',').filter(|s| !s.trim().is_empty()) {
            let (key, value) = pair.split_once('=').ok_or("expected Key=action")?;
            let key = key.trim();
            // F1 and Escape belong to the local overlay/exit. Restrict to
            // supported non-modifier minifb keys, avoiding arbitrary strings.
            let valid = matches!(
                key,
                "Left"
                    | "Right"
                    | "Up"
                    | "Down"
                    | "Enter"
                    | "Home"
                    | "Backspace"
                    | "PageUp"
                    | "PageDown"
                    | "Space"
                    | "Tab"
                    | "End"
                    | "Insert"
                    | "Delete"
            ) || (key.len() == 1 && key.as_bytes()[0].is_ascii_uppercase())
                || (2..=15).any(|n| key == format!("F{n}"))
                || (0..=9).any(|n| key == format!("Key{n}"));
            if !valid {
                return Err(format!("unsupported or reserved key {key}"));
            }
            let action = Action::parse(value.trim()).ok_or_else(|| format!("unknown action {value}"))?;
            if map.insert(key.to_owned(), action).is_some() {
                return Err(format!("duplicate key {key}"));
            }
        }
        Ok(Self(map))
    }
    pub fn get(&self, key: &str) -> Option<Action> {
        self.0.get(key).copied()
    }
}

/// Gate input on a stable generation and focus/overlay ownership. Discard the
/// first batch on entering a new epoch; it may predate that epoch.
#[derive(Default)]
pub struct InputGate(Option<u64>);
impl InputGate {
    pub fn update(&mut self, generation: Option<u64>) -> bool {
        let stable = generation.is_some() && self.0 == generation;
        self.0 = generation;
        stable
    }
}

/// Windows virtual-key names match the public keymap without relying on
/// minifb's sampled key state. F1/F2/Escape remain local overlay shortcuts.
#[cfg(any(windows, test))]
pub(crate) fn virtual_key_name(vk: usize) -> Option<String> {
    let name = match vk {
        0x25 => "Left", 0x26 => "Up", 0x27 => "Right", 0x28 => "Down",
        0x0d => "Enter", 0x24 => "Home", 0x08 => "Backspace",
        0x21 => "PageUp", 0x22 => "PageDown", 0x20 => "Space",
        0x09 => "Tab", 0x23 => "End", 0x2d => "Insert", 0x2e => "Delete",
        0x41..=0x5a => return Some((vk as u8 as char).to_string()),
        0x30..=0x39 => return Some(format!("Key{}",vk-0x30)),
        0x72..=0x7e => return Some(format!("F{}",vk-0x6f)),
        _ => return None,
    };
    Some(name.into())
}

/// Native window-only consumer commands (WM_APPCOMMAND).
pub fn app_command(command: u16) -> Option<Action> {
    Some(Action::Media(match command {
        11 => MediaButton::NextTrack,
        12 => MediaButton::PrevTrack,
        14 => MediaButton::PlayPause,
        46 => MediaButton::Play,
        47 => MediaButton::Pause,
        _ => return None,
    }))
}
pub fn media_virtual_key(key: usize) -> Option<Action> {
    match key {
        0xb0 => app_command(11),
        0xb1 => app_command(12),
        0xb3 => app_command(14),
        _ => None,
    }
}

/// Bounded, window-thread input queue. Native input is discrete, so overload
/// drops whole actions rather than losing a release. A focus loss invalidates
/// both the pending actions and fractional rotary motion.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct NativeControls {
    enabled: bool,
    focus_reset: bool,
    actions: std::collections::VecDeque<Action>,
    wheel_remainder: i32,
}

#[cfg(any(windows, test))]
impl NativeControls {
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn push(&mut self, action: Action) {
        if self.enabled && self.actions.len() < 256 {
            self.actions.push_back(action);
        }
    }
    pub fn wheel(&mut self, delta: i16) {
        if !self.enabled {
            return;
        }
        let total = self.wheel_remainder + i32::from(delta);
        let mut steps = total / 120;
        self.wheel_remainder = total % 120;
        while steps != 0 {
            let chunk = steps.clamp(-127, 127);
            self.push(Action::Rotate(chunk as i8));
            steps -= chunk;
        }
    }
    pub fn focus_lost(&mut self) {
        self.enabled = false;
        self.focus_reset = true;
        self.actions.clear();
        self.wheel_remainder = 0;
    }
    pub fn drain(&mut self, enabled: bool) -> (bool, Vec<Action>) {
        let reset = std::mem::take(&mut self.focus_reset);
        let result = if enabled && self.enabled && !reset {
            self.actions.drain(..).collect()
        } else {
            self.actions.clear();
            self.wheel_remainder = 0;
            Vec::new()
        };
        self.enabled = enabled && !reset;
        (reset, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_navigation_and_rotary_actions_repeat_on_hold() {
        assert!(Action::Move(-127, 0).repeatable());
        assert!(Action::Move(127, 0).repeatable());
        assert!(Action::Move(0, -127).repeatable());
        assert!(Action::Move(0, 127).repeatable());
        assert!(Action::Rotate(-1).repeatable());
        assert!(Action::Rotate(1).repeatable());
        assert!(!Action::Select.repeatable());
        assert!(!Action::Home.repeatable());
        assert!(!Action::Back.repeatable());
        assert!(!Action::Media(MediaButton::PlayPause).repeatable());
        assert!(!Action::Media(MediaButton::NextTrack).repeatable());
        assert!(!Action::Media(MediaButton::PrevTrack).repeatable());
    }

    #[test]
    fn native_virtual_keys_match_default_map_and_reserve_overlay() {
        let map = Keymap::default();
        assert_eq!(map.get(&virtual_key_name(0x25).unwrap()),Some(Action::Move(-127,0)));
        assert_eq!(map.get(&virtual_key_name(0x0d).unwrap()),Some(Action::Select));
        assert_eq!(virtual_key_name(0x77).as_deref(),Some("F8"));
        assert!(virtual_key_name(0x70).is_none());
        assert!(virtual_key_name(0x71).is_none());
        assert!(virtual_key_name(0x1b).is_none());
    }

    #[test]
    fn native_queue_focus_and_wheel_remainder() {
        let mut queue = NativeControls::default();
        assert!(!queue.enabled());
        queue.push(Action::Select);
        assert_eq!(queue.drain(true), (false, vec![]));
        queue.wheel(60);
        assert_eq!(queue.drain(true), (false, vec![]));
        queue.wheel(60);
        assert_eq!(queue.drain(true), (false, vec![Action::Rotate(1)]));
        queue.wheel(-60);
        queue.push(Action::Home);
        queue.focus_lost();
        assert_eq!(queue.drain(true), (true, vec![]));
        assert!(!queue.enabled());
        queue.drain(true);
        queue.wheel(-60);
        assert_eq!(queue.drain(true), (false, vec![]));
        queue.wheel(-60);
        assert_eq!(queue.drain(true), (false, vec![Action::Rotate(-1)]));
        queue.push(Action::Select);
        assert_eq!(queue.drain(false), (false, vec![]));
        assert!(!queue.enabled());
    }

    #[test]
    fn native_queue_bounds_and_large_wheel_deltas() {
        let mut queue = NativeControls::default();
        queue.drain(true);
        queue.wheel(32760);
        assert_eq!(
            queue.drain(true).1,
            vec![Action::Rotate(127), Action::Rotate(127), Action::Rotate(19)]
        );
        for _ in 0..300 {
            queue.push(Action::Select);
        }
        assert_eq!(queue.drain(true).1, vec![Action::Select; 256]);
    }

    #[test]
    fn pulses_release_and_use_existing_reports() {
        assert_eq!(Action::Select.pulse(), Pulse::Knob([1, 0, 0, 0], [0; 4]));
        assert_eq!(Action::Home.pulse(), Pulse::Knob([2, 0, 0, 0], [0; 4]));
        assert_eq!(Action::Back.pulse(), Pulse::Knob([4, 0, 0, 0], [0; 4]));
        assert_eq!(Action::Rotate(-1).pulse(), Pulse::Knob([0, 0, 0, 255], [0; 4]));
        assert_eq!(Action::Move(-127, 0).pulse(), Pulse::Knob([0, 129, 0, 0], [0; 4]));
        assert_eq!(app_command(11).unwrap().pulse(), Pulse::Media([4], [0]));
        assert_eq!(media_virtual_key(0xb3).unwrap().pulse(), Pulse::Media([3], [0]));
        assert_eq!(app_command(10), None); // system volume remains local
    }
    #[test]
    fn configuration_and_reserved_keys() {
        assert_eq!(Keymap::default().get("Enter"), Some(Action::Select));
        assert_eq!(Keymap::parse("A=back").unwrap().get("Enter"), None);
        for invalid in ["F1=back", "Escape=back", "A=nope", "A=back,A=home", "Unknown=home"] {
            assert!(Keymap::parse(invalid).is_err(), "{invalid}");
        }
    }
    #[test]
    fn generation_and_focus_transitions_discard_old_batches() {
        let mut gate = InputGate::default();
        for (generation, accepted) in [
            (Some(1), false),
            (Some(1), true),
            (None, false),
            (Some(1), false),
            (Some(1), true),
            (Some(2), false),
            (Some(2), true),
        ] {
            assert_eq!(gate.update(generation), accepted);
        }
    }
}
