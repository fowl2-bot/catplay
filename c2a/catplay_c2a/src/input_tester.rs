//! Bounded record of head-unit input for an interactive input tester.
//!
//! [`InputTester`] keeps the last [`MAX_INPUT_EVENTS`] touch, rotary and button
//! events and renders them as a versioned JSON document for a future
//! `/api/v1/diagnostics/input` endpoint. It is independent of the frozen
//! `status-v1` and `audio-v1` contracts. Nothing in the live input path calls it
//! yet, and it has no output towards CarPlay or hardware.
//!
//! Events hold only numbers, booleans and fixed names: no descriptors, device
//! or display identifiers, or raw report bytes. Touch coordinates can still
//! reveal what a user tapped, so publishing a snapshot should be opt-in.
//!
//! [`InputTester::record_observed`] is for real head-unit input.
//! [`InputTester::inject_synthetic`] is for offline previews and always marks
//! the entry `synthetic: true`; callers cannot choose the flag. Both share the
//! ring, so synthetic events can evict observed ones.
//!
//! Timestamps are milliseconds of engine uptime. Read them from the engine's
//! monotonic clock for both kinds of event, never from a tester client: an
//! event older than the newest recorded one is rejected.

use std::collections::VecDeque;

use catplay_fb::split_screen::{MAX_DIMENSION, SplitConfig, SplitScreen, Touch};
use serde::Serialize;

use crate::event_history::MAX_UPTIME_MS;

pub const MAX_INPUT_EVENTS: usize = 64;
pub const MAX_INPUT_BYTES: usize = 16 * 1024;
/// Largest rotary step in either direction, the HID knob's logical range.
pub const MAX_ROTARY_DELTA: i8 = 127;

/// One input sample. Touch coordinates are head-unit display pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    Touch { x: u32, y: u32, pressed: bool },
    Rotary { delta: i8 },
    Button { code: u8, pressed: bool },
}

/// Where split-screen routing sent a touch. Coordinates are relative to the
/// CarPlay viewport or the widget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "surface", rename_all = "snake_case")]
pub enum InputTarget {
    Carplay {
        x: u32,
        y: u32,
    },
    Widget {
        widget: &'static str,
        x: u32,
        y: u32,
        cancelled: bool,
    },
    Ignored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RecordedInput {
    pub seq: u32,
    pub timestamp_ms: u64,
    pub synthetic: bool,
    #[serde(flatten)]
    pub event: InputEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<InputTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InputDocument {
    pub schema_version: u8,
    /// Older events have been evicted.
    pub truncated: bool,
    pub events: Vec<RecordedInput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    /// A touch coordinate, or a routed coordinate, is outside the display.
    OutOfBounds,
    /// Zero, or beyond [`MAX_ROTARY_DELTA`].
    InvalidDelta,
    /// A target on a non-touch event, or one whose `pressed` disagrees.
    InvalidTarget,
    /// Older than the newest event, or beyond [`MAX_UPTIME_MS`].
    InvalidTimestamp,
    SequenceExhausted,
}

#[derive(Debug)]
pub struct InputTester {
    events: VecDeque<RecordedInput>,
    next_seq: Option<u32>,
    truncated: bool,
    last_timestamp_ms: u64,
    width: u32,
    height: u32,
    /// Routes synthetic touches only, so they never disturb the contact state
    /// of the live split screen.
    preview: SplitScreen,
}

impl InputTester {
    /// `width` x `height` is the head unit's main display, and `config` the
    /// split screen used to preview synthetic touches. Returns `None` for a zero
    /// or oversized display. Create a new tester when either changes.
    pub fn new(config: SplitConfig, width: u32, height: u32) -> Option<Self> {
        let valid = 1..=MAX_DIMENSION;
        (valid.contains(&width) && valid.contains(&height)).then(|| Self {
            events: VecDeque::with_capacity(MAX_INPUT_EVENTS),
            next_seq: Some(1),
            truncated: false,
            last_timestamp_ms: 0,
            width,
            height,
            preview: SplitScreen::new(config, width, height),
        })
    }

    /// Record real head-unit input. `routed` is what the live split screen
    /// returned for this touch, if it routed it. Returns the sequence number.
    pub fn record_observed(&mut self, timestamp_ms: u64, event: InputEvent, routed: Option<Touch>) -> Result<u32, InputError> {
        let seq = self.admit(timestamp_ms, event)?;
        let target = routed
            .map(|routed| self.target(event, routed))
            .transpose()?;
        self.push(seq, timestamp_ms, false, event, target);
        Ok(seq)
    }

    /// Record a test event. A touch is routed through the preview split screen,
    /// with the same drag clamping and contact ownership as the live one.
    pub fn inject_synthetic(&mut self, timestamp_ms: u64, event: InputEvent) -> Result<u32, InputError> {
        let seq = self.admit(timestamp_ms, event)?;
        // Route on a copy and commit it only after the target validates, so a
        // rejected touch never moves the preview contact.
        let mut preview = self.preview.clone();
        let target = match event {
            InputEvent::Touch { x, y, pressed } => Some(self.target(event, preview.touch(x, y, pressed))?),
            InputEvent::Rotary { .. } | InputEvent::Button { .. } => None,
        };
        self.preview = preview;
        self.push(seq, timestamp_ms, true, event, target);
        Ok(seq)
    }

    pub fn snapshot(&self) -> InputDocument {
        InputDocument {
            schema_version: 1,
            truncated: self.truncated,
            events: self.events.iter().copied().collect(),
        }
    }

    /// The snapshot as JSON, or `None` rather than more than
    /// [`MAX_INPUT_BYTES`].
    pub fn snapshot_json(&self) -> Option<String> {
        serde_json::to_string(&self.snapshot())
            .ok()
            .filter(|json| json.len() <= MAX_INPUT_BYTES)
    }

    /// Validate an event and return the sequence number it would take.
    fn admit(&self, timestamp_ms: u64, event: InputEvent) -> Result<u32, InputError> {
        if timestamp_ms < self.last_timestamp_ms || timestamp_ms > MAX_UPTIME_MS {
            return Err(InputError::InvalidTimestamp);
        }
        match event {
            InputEvent::Touch { x, y, .. } if x >= self.width || y >= self.height => {
                return Err(InputError::OutOfBounds);
            }
            InputEvent::Rotary { delta } if delta == 0 || delta.unsigned_abs() > MAX_ROTARY_DELTA as u8 => {
                return Err(InputError::InvalidDelta);
            }
            _ => {}
        }
        self.next_seq.ok_or(InputError::SequenceExhausted)
    }

    /// Turn a routed touch into a target. Routed coordinates are relative to the
    /// CarPlay viewport or the widget rect, which the split screen has already
    /// clamped. The check here only confirms they fit inside the display, a
    /// sanity bound. It does not check the viewport or widget rect itself,
    /// because the live layout is not available to the tester.
    fn target(&self, event: InputEvent, routed: Touch) -> Result<InputTarget, InputError> {
        let InputEvent::Touch { pressed, .. } = event else {
            return Err(InputError::InvalidTarget);
        };
        let (target, x, y, routed_pressed) = match routed {
            Touch::CarPlay { x, y, pressed } => (InputTarget::Carplay { x, y }, x, y, pressed),
            Touch::Widget {
                id,
                x,
                y,
                pressed,
                cancelled,
            } => {
                let widget = id.as_str();
                (InputTarget::Widget { widget, x, y, cancelled }, x, y, pressed)
            }
            Touch::Ignored => return Ok(InputTarget::Ignored),
        };
        if routed_pressed != pressed {
            Err(InputError::InvalidTarget)
        } else if x >= self.width || y >= self.height {
            Err(InputError::OutOfBounds)
        } else {
            Ok(target)
        }
    }

    fn push(&mut self, seq: u32, timestamp_ms: u64, synthetic: bool, event: InputEvent, target: Option<InputTarget>) {
        self.next_seq = seq.checked_add(1);
        self.last_timestamp_ms = timestamp_ms;
        if self.events.len() == MAX_INPUT_EVENTS {
            self.events.pop_front();
            self.truncated = true;
        }
        self.events.push_back(RecordedInput {
            seq,
            timestamp_ms,
            synthetic,
            event,
            target,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_fb::split_screen::WidgetId;
    use serde_json::json;

    const ROTATE: InputEvent = InputEvent::Rotary { delta: 1 };

    fn touch(x: u32, y: u32, pressed: bool) -> InputEvent {
        InputEvent::Touch { x, y, pressed }
    }

    fn tester() -> InputTester {
        InputTester::new(SplitConfig::parse("side", "clock,audio"), 800, 480).unwrap()
    }

    fn targets(tester: &InputTester) -> Vec<Option<InputTarget>> {
        tester.snapshot().events.iter().map(|e| e.target).collect()
    }

    #[test]
    fn display_dimensions_are_bounded() {
        for (w, h) in [(0, 480), (800, 0), (MAX_DIMENSION + 1, 480), (800, MAX_DIMENSION + 1)] {
            assert!(InputTester::new(SplitConfig::default(), w, h).is_none());
        }
        assert!(InputTester::new(SplitConfig::default(), MAX_DIMENSION, MAX_DIMENSION).is_some());
    }

    #[test]
    fn ring_wraps_and_sequence_stays_monotonic() {
        let mut tester = tester();
        for i in 0..MAX_INPUT_EVENTS as u64 {
            tester.record_observed(i, ROTATE, None).unwrap();
        }
        assert!(!tester.snapshot().truncated);
        for i in 64..200 {
            // Equal timestamps are allowed; seq still orders them.
            assert_eq!(tester.record_observed(100 + i / 2 * 2, ROTATE, None), Ok(i as u32 + 1));
        }
        let doc = tester.snapshot();
        assert!(doc.truncated);
        assert_eq!(doc.events.len(), MAX_INPUT_EVENTS);
        assert!(doc.events.iter().map(|e| e.seq).eq(137..=200));
        assert!(
            doc.events
                .windows(2)
                .all(|w| w[0].timestamp_ms <= w[1].timestamp_ms)
        );
    }

    #[test]
    fn timestamps_and_sequence_never_wrap_or_regress() {
        let mut tester = tester();
        tester.record_observed(10, ROTATE, None).unwrap();
        for bad in [9, MAX_UPTIME_MS + 1] {
            assert_eq!(tester.record_observed(bad, ROTATE, None), Err(InputError::InvalidTimestamp));
            assert_eq!(tester.inject_synthetic(bad, ROTATE), Err(InputError::InvalidTimestamp));
        }
        tester.next_seq = Some(u32::MAX);
        assert_eq!(tester.record_observed(11, ROTATE, None), Ok(u32::MAX));
        assert_eq!(tester.inject_synthetic(12, ROTATE), Err(InputError::SequenceExhausted));
        assert_eq!(tester.snapshot().events.len(), 2);
    }

    #[test]
    fn touch_and_rotary_bounds_are_enforced() {
        let mut tester = tester();
        for (x, y) in [(800, 0), (0, 480), (u32::MAX, u32::MAX)] {
            assert_eq!(tester.record_observed(1, touch(x, y, true), None), Err(InputError::OutOfBounds));
            assert_eq!(tester.inject_synthetic(1, touch(x, y, true)), Err(InputError::OutOfBounds));
        }
        for delta in [0, i8::MIN] {
            assert_eq!(
                tester.inject_synthetic(1, InputEvent::Rotary { delta }),
                Err(InputError::InvalidDelta)
            );
        }
        assert!(tester.snapshot().events.is_empty());
        for event in [
            touch(0, 0, true),
            touch(799, 479, false),
            InputEvent::Rotary { delta: -127 },
            InputEvent::Rotary { delta: 127 },
            InputEvent::Button {
                code: u8::MAX,
                pressed: true,
            },
        ] {
            tester.record_observed(1, event, None).unwrap();
        }
    }

    #[test]
    fn observed_targets_are_validated() {
        let mut tester = tester();
        let carplay = |x, pressed| Some(Touch::CarPlay { x, y: 2, pressed });
        assert_eq!(
            tester.record_observed(1, ROTATE, Some(Touch::Ignored)),
            Err(InputError::InvalidTarget)
        );
        assert_eq!(
            tester.record_observed(1, touch(1, 2, true), carplay(1, false)),
            Err(InputError::InvalidTarget)
        );
        assert_eq!(
            tester.record_observed(1, touch(1, 2, true), carplay(800, true)),
            Err(InputError::OutOfBounds)
        );
        assert_eq!(tester.record_observed(1, touch(1, 2, true), carplay(1, true)), Ok(1));
        let widget = Touch::Widget {
            id: WidgetId::Clock,
            x: 3,
            y: 4,
            pressed: false,
            cancelled: true,
        };
        tester
            .record_observed(2, touch(700, 4, false), Some(widget))
            .unwrap();
        assert_eq!(
            targets(&tester),
            [
                Some(InputTarget::Carplay { x: 1, y: 2 }),
                Some(InputTarget::Widget {
                    widget: "clock",
                    x: 3,
                    y: 4,
                    cancelled: true
                }),
            ]
        );
    }

    #[test]
    fn synthetic_touches_use_split_routing_and_stay_flagged() {
        let mut tester = tester();
        tester.inject_synthetic(1, touch(10, 20, true)).unwrap();
        // Real input and a rejected injection leave the preview contact alone.
        tester
            .record_observed(2, touch(610, 250, true), None)
            .unwrap();
        assert!(tester.inject_synthetic(3, touch(800, 0, false)).is_err());
        // A drag into the widget strip stays with CarPlay and clamps.
        tester.inject_synthetic(4, touch(700, 30, false)).unwrap();
        tester.inject_synthetic(5, touch(610, 250, true)).unwrap();
        tester.inject_synthetic(6, ROTATE).unwrap();
        tester
            .inject_synthetic(7, InputEvent::Button { code: 2, pressed: true })
            .unwrap();

        let doc = tester.snapshot();
        let flags: Vec<bool> = doc.events.iter().map(|e| e.synthetic).collect();
        assert_eq!(flags, [true, false, true, true, true, true]);
        assert_eq!(
            targets(&tester),
            [
                Some(InputTarget::Carplay { x: 10, y: 20 }),
                None,
                Some(InputTarget::Carplay { x: 599, y: 30 }),
                Some(InputTarget::Widget {
                    widget: "audio",
                    x: 10,
                    y: 10,
                    cancelled: false
                }),
                None,
                None,
            ]
        );
    }

    #[test]
    fn json_has_the_exact_v1_shape() {
        let mut tester = tester();
        tester.inject_synthetic(1, touch(10, 20, true)).unwrap();
        tester
            .record_observed(2, InputEvent::Rotary { delta: -3 }, None)
            .unwrap();
        tester
            .record_observed(3, InputEvent::Button { code: 4, pressed: false }, None)
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&tester.snapshot_json().unwrap()).unwrap();
        assert_eq!(
            value,
            json!({"schema_version": 1, "truncated": false, "events": [
                {"seq": 1, "timestamp_ms": 1, "synthetic": true, "kind": "touch",
                 "x": 10, "y": 20, "pressed": true, "target": {"surface": "carplay", "x": 10, "y": 20}},
                {"seq": 2, "timestamp_ms": 2, "synthetic": false, "kind": "rotary", "delta": -3},
                {"seq": 3, "timestamp_ms": 3, "synthetic": false, "kind": "button", "code": 4, "pressed": false},
            ]})
        );
    }

    #[test]
    fn largest_possible_snapshot_fits_the_byte_bound() {
        let max = MAX_DIMENSION - 1;
        let mut tester = InputTester::new(SplitConfig::default(), MAX_DIMENSION, MAX_DIMENSION).unwrap();
        tester.next_seq = Some(u32::MAX - 100);
        let widget = Touch::Widget {
            id: WidgetId::Connection,
            x: max,
            y: max,
            pressed: false,
            cancelled: false,
        };
        for _ in 0..=MAX_INPUT_EVENTS {
            tester
                .record_observed(MAX_UPTIME_MS, touch(max, max, false), Some(widget))
                .unwrap();
        }
        let json = tester.snapshot_json().expect("within MAX_INPUT_BYTES");
        assert!(json.len() <= MAX_INPUT_BYTES);
    }
}
