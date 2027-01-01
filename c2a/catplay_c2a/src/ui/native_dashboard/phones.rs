// Phone picker screens on the native Connections page: list, one phone's
// actions, and the confirmations for a switch and for forgetting a phone.
//
// The screens are a pure function of the picker state and a phone-list snapshot.
// The same lines draw the screen and answer touch hits, so what is drawn is what
// can be tapped. Choosing a change never acts here: it leaves one single-use
// `PhoneAction` that the runner revalidates against a fresh list.
//
// An action fires only when the exact screen being asked about was presented
// and the input is newer than that presentation. Anything else is dropped.
use super::{
    layout::{BACK, Rect},
    menu::Input,
    presentation::{PhoneState, Tone},
};
use crate::phone_picker::{ActionKind, PhoneAction, PhoneEntry, PhoneId, Snapshot};
use std::time::Instant;

pub const PAGE_SIZE: usize = 3;

const fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
    Rect { x, y, w, h }
}
pub const HEADER: Rect = rect(60, 40, 880, 140);
/// First row at y190, then every 110: three rows end at 510.
pub const fn row(i: usize) -> Rect {
    rect(60, 190 + 110 * i as u16, 880, 100)
}
pub const PREV: Rect = rect(60, 520, 430, 100);
pub const NEXT: Rect = rect(510, 520, 430, 100);
pub const PAIR: Rect = rect(60, 630, 880, 100);
pub const NOTE: Rect = rect(60, 735, 880, 45);
const CONFIRM_TEXT: Rect = rect(60, 190, 880, 100);
const CONFIRM_NOTE: Rect = rect(60, 300, 880, 90);
pub const CONFIRM_NO: Rect = rect(60, 420, 420, 200);
pub const CONFIRM_YES: Rect = rect(520, 420, 420, 200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Phone(usize),
    Prev,
    Next,
    Pair,
    Back,
    Switch,
    Resume,
    Disconnect,
    Forget,
    Yes,
    No,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Line {
    pub bounds: Rect,
    pub label: String,
    pub value: String,
    pub tone: Tone,
    pub target: Option<Target>,
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Line")
            .field("tone", &self.tone)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Key {
    screen: u8,
    page: usize,
    id: Option<PhoneId>,
}

/// What to draw. Carries phone names, so `Debug` shows only its shape.
#[derive(Clone, PartialEq, Eq)]
pub struct PhonesView {
    pub lines: Vec<Line>,
    key: Key,
}

impl std::fmt::Debug for PhonesView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhonesView")
            .field("screen", &self.key.screen)
            .field("lines", &self.lines.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    List,
    Detail(PhoneId),
    /// The list generation the confirmation was opened on.
    ConfirmSwitch(PhoneId, u64),
    ConfirmForget(PhoneId, u64),
}

/// What the surroundings allow and show.
pub struct Ctx<'a> {
    pub snapshot: &'a Snapshot,
    pub phone: PhoneState,
    /// No phone session is running, so pairing can be offered.
    pub idle: bool,
    /// The kernel backend's pairing window, when that backend is in use.
    pub pairing_window: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    None,
    Close,
    OpenPairing,
}

#[derive(Clone)]
pub struct Picker {
    screen: Screen,
    page: usize,
    focus: usize,
    pressed: Option<Target>,
    visible: Option<PhonesView>,
    since: Option<Instant>,
    key_since: Option<Instant>,
    pending: Option<PhoneAction>,
}

fn pages(entries: usize) -> usize {
    entries.div_ceil(PAGE_SIZE).max(1)
}

fn text(bounds: Rect, label: impl Into<String>, value: impl Into<String>, tone: Tone) -> Line {
    Line {
        bounds,
        label: label.into(),
        value: value.into(),
        tone,
        target: None,
    }
}

fn button(bounds: Rect, label: impl Into<String>, value: impl Into<String>, target: Target) -> Line {
    Line {
        target: Some(target),
        ..text(bounds, label, value, Tone::Normal)
    }
}

fn display_name(entry: &PhoneEntry, index: usize) -> String {
    entry.name.clone().unwrap_or_else(|| format!("Phone {}", index + 1))
}

fn state_label(ctx: &Ctx, entry: &PhoneEntry) -> &'static str {
    let list = &ctx.snapshot.list;
    if list.switching == Some(entry.id) {
        return "Connecting";
    }
    let active = list.active == Some(entry.id);
    if entry.connected || (active && ctx.phone == PhoneState::Connected) {
        "Connected"
    } else if active && ctx.phone == PhoneState::Connecting {
        "Connecting"
    } else {
        "Paired"
    }
}

impl Picker {
    pub fn new() -> Self {
        Self {
            screen: Screen::List,
            page: 0,
            focus: 0,
            pressed: None,
            visible: None,
            since: None,
            key_since: None,
            pending: None,
        }
    }

    pub fn take_action(&mut self) -> Option<PhoneAction> {
        self.pending.take()
    }

    /// Keeps the screen consistent with the newest list: a phone that vanished
    /// sends the screen back to the list, and a confirmation opened on an older
    /// list falls back to the phone's actions so it is asked again.
    pub fn sync(&mut self, ctx: &Ctx) {
        let entries = &ctx.snapshot.list.entries;
        self.page = self.page.min(pages(entries.len()) - 1);
        let listed = |id: PhoneId| entries.iter().any(|e| e.id == id);
        let next = match self.screen {
            Screen::List => return,
            Screen::Detail(id) if !listed(id) => Screen::List,
            Screen::ConfirmSwitch(id, _) | Screen::ConfirmForget(id, _) if !listed(id) => Screen::List,
            Screen::ConfirmSwitch(id, g) | Screen::ConfirmForget(id, g) if g != ctx.snapshot.generation => Screen::Detail(id),
            _ => return,
        };
        self.go(next);
    }

    fn go(&mut self, screen: Screen) {
        self.screen = screen;
        self.focus = 0;
        self.pressed = None;
    }

    fn entry_of<'a>(ctx: &'a Ctx, id: PhoneId) -> Option<(usize, &'a PhoneEntry)> {
        ctx.snapshot.list.entries.iter().enumerate().find(|(_, e)| e.id == id)
    }

    fn build(&self, ctx: &Ctx) -> (Key, Vec<Line>) {
        let list = &ctx.snapshot.list;
        let mut lines = vec![];
        let mut key = Key {
            screen: 0,
            page: 0,
            id: None,
        };
        match self.screen {
            Screen::List => {
                key.page = self.page;
                lines.push(text(HEADER, "Phones", "", Tone::Title));
                let start = self.page * PAGE_SIZE;
                if list.bonds_unavailable {
                    // Nothing says which phones are still paired, so none is
                    // offered. What the receiver is doing stays controllable.
                    lines.push(text(row(0), "Paired phones unavailable", "", Tone::Muted));
                    if list.held {
                        lines.push(button(row(1), "Resume connections", "", Target::Resume));
                    } else if list.linked {
                        lines.push(button(row(1), "Disconnect phone", "", Target::Disconnect));
                    }
                } else if list.entries.is_empty() {
                    lines.push(text(row(0), "No paired phones", "", Tone::Muted));
                }
                for (slot, (i, e)) in list.entries.iter().enumerate().skip(start).take(PAGE_SIZE).enumerate() {
                    lines.push(button(row(slot), display_name(e, i), state_label(ctx, e), Target::Phone(i)));
                }
                let total = pages(list.entries.len());
                if total > 1 {
                    if self.page > 0 {
                        lines.push(button(PREV, "Previous", "", Target::Prev));
                    }
                    if self.page + 1 < total {
                        lines.push(button(NEXT, "Next", "", Target::Next));
                    }
                }
                if ctx.idle {
                    let open = ctx.pairing_window == Some(true);
                    let label = if open { "Pairing open" } else { "Pair new phone" };
                    if ctx.pairing_window == Some(false) {
                        lines.push(button(PAIR, label, list.bt_name.clone(), Target::Pair));
                    } else {
                        lines.push(text(PAIR, label, list.bt_name.clone(), Tone::Normal));
                    }
                }
                if let Some(notice) = list.notice {
                    lines.push(text(NOTE, notice.label(), "", Tone::Muted));
                } else if total > 1 {
                    lines.push(text(NOTE, format!("Page {} of {}", self.page + 1, total), "", Tone::Muted));
                }
            }
            Screen::Detail(id) => {
                key.screen = 1;
                key.id = Some(id);
                if let Some((i, e)) = Self::entry_of(ctx, id) {
                    lines.push(text(HEADER, display_name(e, i), "", Tone::Title));
                    lines.push(text(row(0), "Status", state_label(ctx, e), Tone::Normal));
                    // Disconnect and switch act on the receiver's active phone,
                    // which a Bluetooth link alone does not make.
                    let active = list.active == Some(id);
                    let mut slot = 1;
                    let mut add = |label: &str, value: &str, target| {
                        lines.push(button(row(slot), label, value, target));
                        slot += 1;
                    };
                    if !active && list.switching.is_none() {
                        add("Switch to this phone", "", Target::Switch);
                    }
                    if list.held {
                        add("Resume connections", "", Target::Resume);
                    }
                    if active && !list.held {
                        add("Disconnect", "", Target::Disconnect);
                    }
                    add("Forget this phone", "", Target::Forget);
                    if let Some(notice) = list.notice {
                        lines.push(text(NOTE, notice.label(), "", Tone::Muted));
                    }
                }
            }
            Screen::ConfirmSwitch(id, _) | Screen::ConfirmForget(id, _) => {
                let switch = matches!(self.screen, Screen::ConfirmSwitch(..));
                key.screen = if switch { 2 } else { 3 };
                key.id = Some(id);
                let name = Self::entry_of(ctx, id).map(|(i, e)| display_name(e, i)).unwrap_or_default();
                lines.push(text(HEADER, if switch { "Switch phone?" } else { "Forget phone?" }, "", Tone::Title));
                lines.push(text(CONFIRM_TEXT, name, "", Tone::Normal));
                lines.push(text(
                    CONFIRM_NOTE,
                    if switch {
                        "Disconnects the current phone once. Your phone order stays."
                    } else {
                        "Removes the pairing. It has to be paired again."
                    },
                    "",
                    Tone::Muted,
                ));
                lines.push(button(CONFIRM_NO, "Cancel", "", Target::No));
                lines.push(button(CONFIRM_YES, if switch { "Switch" } else { "Forget" }, "", Target::Yes));
            }
        }
        if !matches!(self.screen, Screen::ConfirmSwitch(..) | Screen::ConfirmForget(..)) {
            lines.push(button(BACK, "Back", "", Target::Back));
        }
        let targets = lines.iter().filter(|l| l.target.is_some()).count();
        let focus = self.focus.min(targets.saturating_sub(1));
        let mut seen = 0;
        for line in lines.iter_mut().filter(|l| l.target.is_some()) {
            if seen == focus {
                line.tone = Tone::Focus;
            }
            seen += 1;
        }
        (key, lines)
    }

    pub fn view(&self, ctx: &Ctx) -> PhonesView {
        let (key, lines) = self.build(ctx);
        PhonesView { lines, key }
    }

    /// The renderer delivered `view`. Only what has been seen can be acted on.
    pub fn presented(&mut self, view: &PhonesView, ctx: &Ctx, now: Instant) {
        if self.view(ctx) != *view {
            return;
        }
        if self.visible.as_ref().is_none_or(|old| old.key != view.key) {
            self.key_since = Some(now);
        }
        if self.visible.as_ref() != Some(view) {
            self.since = Some(now);
        }
        self.visible = Some(view.clone());
    }

    /// Forgets what was shown, e.g. after another screen used the display.
    pub fn reset_visibility(&mut self) {
        self.visible = None;
        self.since = None;
        self.key_since = None;
        self.pressed = None;
    }

    fn hit(view: &PhonesView, x: u16, y: u16) -> Option<Target> {
        view.lines.iter().find(|l| l.target.is_some() && l.bounds.contains(x, y)).and_then(|l| l.target)
    }

    pub fn input(&mut self, input: Input, t: Instant, ctx: &Ctx) -> Outcome {
        self.sync(ctx);
        let desired = self.view(ctx);
        let current = self.visible.as_ref() == Some(&desired) && self.since.is_some_and(|s| t >= s);
        let same_screen = self.visible.as_ref().is_some_and(|v| v.key == desired.key) && self.key_since.is_some_and(|s| t >= s);
        let targets: Vec<Target> = desired.lines.iter().filter_map(|l| l.target).collect();
        let focused = targets.get(self.focus.min(targets.len().saturating_sub(1))).copied();
        match input {
            Input::Next | Input::Previous if same_screen && !targets.is_empty() => {
                let n = targets.len();
                let at = self.focus.min(n - 1);
                self.focus = if input == Input::Next { (at + 1) % n } else { (at + n - 1) % n };
                self.pressed = None;
            }
            Input::Select if current => {
                self.pressed = None;
                if let Some(target) = focused {
                    return self.activate(target, ctx);
                }
            }
            Input::Back if current => {
                self.pressed = None;
                let target = if matches!(self.screen, Screen::ConfirmSwitch(..) | Screen::ConfirmForget(..)) {
                    Target::No
                } else {
                    Target::Back
                };
                return self.activate(target, ctx);
            }
            Input::Home => {
                self.pressed = None;
                return Outcome::Close;
            }
            Input::Down(x, y) if same_screen => {
                // A touch never moves the knob focus: that would change the
                // picture and make the release look stale.
                self.pressed = Self::hit(&desired, x, y);
            }
            Input::Move(x, y) => {
                if self.pressed != Self::hit(&desired, x, y) {
                    self.pressed = None;
                }
            }
            Input::Up(x, y) => {
                let pressed = self.pressed.take();
                if current && pressed.is_some() && pressed == Self::hit(&desired, x, y) {
                    return self.activate(pressed.unwrap_or(Target::Back), ctx);
                }
            }
            _ => self.pressed = None,
        }
        Outcome::None
    }

    fn emit(&mut self, ctx: &Ctx, id: Option<PhoneId>, kind: ActionKind) {
        if self.pending.is_none() {
            self.pending = Some(PhoneAction {
                generation: ctx.snapshot.generation,
                id,
                kind,
            });
        }
    }

    fn activate(&mut self, target: Target, ctx: &Ctx) -> Outcome {
        let list = &ctx.snapshot.list;
        match (target, self.screen) {
            (Target::Phone(i), Screen::List) => {
                if let Some(e) = list.entries.get(i) {
                    self.go(Screen::Detail(e.id));
                }
            }
            (Target::Prev, Screen::List) => {
                self.page = self.page.saturating_sub(1);
                self.focus = 0;
            }
            (Target::Next, Screen::List) => {
                self.page = (self.page + 1).min(pages(list.entries.len()) - 1);
                self.focus = 0;
            }
            (Target::Pair, Screen::List) if ctx.idle && ctx.pairing_window == Some(false) => return Outcome::OpenPairing,
            (Target::Back, Screen::List) => return Outcome::Close,
            (Target::Back, Screen::Detail(_)) => self.go(Screen::List),
            (Target::Back | Target::No, Screen::ConfirmSwitch(id, _) | Screen::ConfirmForget(id, _)) => self.go(Screen::Detail(id)),
            (Target::Switch, Screen::Detail(id)) => self.go(Screen::ConfirmSwitch(id, ctx.snapshot.generation)),
            (Target::Forget, Screen::Detail(id)) => self.go(Screen::ConfirmForget(id, ctx.snapshot.generation)),
            (Target::Resume, Screen::Detail(id)) => self.emit(ctx, Some(id), ActionKind::Resume),
            (Target::Disconnect, Screen::Detail(id)) => self.emit(ctx, Some(id), ActionKind::Disconnect),
            (Target::Resume, Screen::List) if list.bonds_unavailable && list.held => self.emit(ctx, None, ActionKind::Resume),
            (Target::Disconnect, Screen::List) if list.bonds_unavailable && list.linked && !list.held => {
                self.emit(ctx, None, ActionKind::Disconnect)
            }
            (Target::Yes, Screen::ConfirmSwitch(id, _)) => {
                self.emit(ctx, Some(id), ActionKind::Switch);
                self.go(Screen::List);
            }
            (Target::Yes, Screen::ConfirmForget(id, _)) => {
                self.emit(ctx, Some(id), ActionKind::Forget);
                self.go(Screen::List);
            }
            _ => {}
        }
        Outcome::None
    }
}

/// Each picker screen for `ctx`, for renderer captures: the list pages, then
/// the first phone's actions and both confirmations.
#[cfg(test)]
pub(crate) fn preview_screens(ctx: &Ctx) -> Vec<(String, PhonesView)> {
    let mut out = vec![];
    let list = &ctx.snapshot.list;
    for page in 0..pages(list.entries.len()) {
        let mut p = Picker::new();
        p.page = page;
        out.push((format!("list-{}", page + 1), p.view(ctx)));
    }
    if let Some(first) = list.entries.first() {
        let g = ctx.snapshot.generation;
        for (name, screen) in [
            ("detail", Screen::Detail(first.id)),
            ("confirm-switch", Screen::ConfirmSwitch(first.id, g)),
            ("confirm-forget", Screen::ConfirmForget(first.id, g)),
        ] {
            let mut p = Picker::new();
            p.screen = screen;
            out.push((name.into(), p.view(ctx)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phone_picker::{sample_list, sample_mac};
    use std::time::Duration;

    const G: u64 = 7;

    fn snap(n: u8) -> Snapshot {
        Snapshot {
            generation: G,
            list: sample_list(n),
        }
    }

    fn ctx(s: &Snapshot) -> Ctx<'_> {
        Ctx {
            snapshot: s,
            phone: PhoneState::Disconnected,
            idle: true,
            pairing_window: None,
        }
    }

    struct Rig {
        p: Picker,
        t0: Instant,
        tick: u64,
    }

    impl Rig {
        fn new() -> Self {
            Rig {
                p: Picker::new(),
                t0: Instant::now(),
                tick: 0,
            }
        }
        fn at(&mut self) -> Instant {
            self.tick += 10;
            self.t0 + Duration::from_millis(self.tick)
        }
        /// Shows the current screen, then returns an input time after it.
        fn show(&mut self, c: &Ctx) {
            let v = self.p.view(c);
            let now = self.at();
            self.p.presented(&v, c, now);
        }
        fn press(&mut self, input: Input, c: &Ctx) -> Outcome {
            let t = self.at();
            self.p.input(input, t, c)
        }
        fn tap(&mut self, target: Target, c: &Ctx) -> Outcome {
            let v = self.p.view(c);
            let b = v.lines.iter().find(|l| l.target == Some(target)).expect("target drawn").bounds;
            let (x, y) = (b.x + b.w / 2, b.y + b.h / 2);
            assert_eq!(self.press(Input::Down(x, y), c), Outcome::None);
            self.press(Input::Up(x, y), c)
        }
        fn targets(&self, c: &Ctx) -> Vec<Target> {
            self.p.view(c).lines.iter().filter_map(|l| l.target).collect()
        }
    }

    #[test]
    fn empty_list_offers_only_pairing_and_back() {
        let s = snap(0);
        let rig = Rig::new();
        let v = rig.p.view(&ctx(&s));
        assert!(v.lines.iter().any(|l| l.label == "No paired phones" && l.target.is_none()));
        assert_eq!(rig.targets(&ctx(&s)), vec![Target::Back]);
    }

    #[test]
    fn many_phones_page_and_every_phone_is_reachable() {
        let s = snap(8);
        let c = ctx(&s);
        let mut rig = Rig::new();
        let mut seen = vec![];
        for _ in 0..3 {
            rig.show(&c);
            for t in rig.targets(&c) {
                if let Target::Phone(i) = t {
                    seen.push(i);
                }
            }
            if rig.targets(&c).contains(&Target::Next) {
                assert_eq!(rig.tap(Target::Next, &c), Outcome::None);
            }
        }
        assert_eq!(seen, (0..8).collect::<Vec<_>>());
        // Page labels: the last page has a Previous and no Next.
        rig.show(&c);
        let t = rig.targets(&c);
        assert!(t.contains(&Target::Prev) && !t.contains(&Target::Next));
        assert!(rig.p.view(&c).lines.iter().any(|l| l.label == "Page 3 of 3"));
    }

    #[test]
    fn knob_reaches_paging_and_pairing_rows() {
        let s = snap(5);
        let c = ctx(&s);
        let mut rig = Rig::new();
        rig.show(&c);
        assert_eq!(rig.targets(&c), vec![Target::Phone(0), Target::Phone(1), Target::Phone(2), Target::Next, Target::Back]);
        for _ in 0..3 {
            rig.press(Input::Next, &c);
            rig.show(&c);
        }
        rig.press(Input::Select, &c);
        rig.show(&c);
        assert!(rig.targets(&c).contains(&Target::Prev));
    }

    #[test]
    fn input_before_the_screen_was_shown_does_nothing() {
        let s = snap(2);
        let c = ctx(&s);
        let mut rig = Rig::new();
        // Never presented.
        assert_eq!(rig.press(Input::Select, &c), Outcome::None);
        assert!(matches!(rig.p.screen, Screen::List));
        rig.show(&c);
        let shown = rig.at();
        // Input older than the presentation is stale.
        let stale = rig.t0;
        rig.p.input(Input::Select, stale, &c);
        assert!(matches!(rig.p.screen, Screen::List));
        rig.p.input(Input::Select, shown, &c);
        assert!(matches!(rig.p.screen, Screen::Detail(_)));
    }

    fn to_detail(rig: &mut Rig, c: &Ctx) {
        rig.show(c);
        rig.press(Input::Select, c);
        rig.show(c);
        assert!(matches!(rig.p.screen, Screen::Detail(_)));
    }

    #[test]
    fn switch_needs_a_confirmation_and_fires_once() {
        let s = snap(2);
        let c = ctx(&s);
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        assert_eq!(rig.targets(&c), vec![Target::Switch, Target::Forget, Target::Back]);
        rig.tap(Target::Switch, &c);
        assert!(rig.p.take_action().is_none(), "the confirmation comes first");
        rig.show(&c);
        // Default focus is the safe choice.
        assert_eq!(rig.targets(&c), vec![Target::No, Target::Yes]);
        rig.press(Input::Select, &c);
        assert!(rig.p.take_action().is_none());
        rig.show(&c);
        assert!(matches!(rig.p.screen, Screen::Detail(_)));
        rig.tap(Target::Switch, &c);
        rig.show(&c);
        rig.tap(Target::Yes, &c);
        let action = rig.p.take_action().expect("switch chosen");
        assert_eq!((action.kind, action.generation, action.id), (ActionKind::Switch, G, Some(PhoneId(sample_mac(1)))));
        assert!(rig.p.take_action().is_none());
        assert!(matches!(rig.p.screen, Screen::List));
    }

    #[test]
    fn forget_is_confirmed_and_cancel_leaves_the_bond_alone() {
        let s = snap(1);
        let c = ctx(&s);
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        rig.tap(Target::Forget, &c);
        rig.show(&c);
        rig.tap(Target::No, &c);
        assert!(rig.p.take_action().is_none());
        rig.show(&c);
        rig.tap(Target::Forget, &c);
        rig.show(&c);
        rig.tap(Target::Yes, &c);
        assert_eq!(rig.p.take_action().map(|a| a.kind), Some(ActionKind::Forget));
    }

    #[test]
    fn a_tap_must_end_on_the_target_it_started_on() {
        let s = snap(1);
        let c = ctx(&s);
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        rig.tap(Target::Switch, &c);
        rig.show(&c);
        let yes = CONFIRM_YES;
        let no = CONFIRM_NO;
        rig.press(Input::Down(yes.x + 5, yes.y + 5), &c);
        rig.press(Input::Up(no.x + 5, no.y + 5), &c);
        assert!(rig.p.take_action().is_none());
        // Slide off and back does not count either.
        rig.press(Input::Down(yes.x + 5, yes.y + 5), &c);
        rig.press(Input::Move(0, 0), &c);
        rig.press(Input::Up(yes.x + 5, yes.y + 5), &c);
        assert!(rig.p.take_action().is_none());
    }

    #[test]
    fn a_list_change_under_a_confirmation_asks_again() {
        let s = snap(2);
        let c = ctx(&s);
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        rig.tap(Target::Forget, &c);
        rig.show(&c);
        // Same phones, but the list changed (for example a WebUI command ran).
        let mut newer = snap(2);
        newer.generation = G + 1;
        let c2 = ctx(&newer);
        assert_eq!(rig.tap_blocked(&c2), None);
        assert!(matches!(rig.p.screen, Screen::Detail(_)));
    }

    impl Rig {
        /// Taps Yes if a confirmation is still up; returns any action.
        fn tap_blocked(&mut self, c: &Ctx) -> Option<PhoneAction> {
            self.p.sync(c);
            if self.targets(c).contains(&Target::Yes) {
                self.show(c);
                self.tap(Target::Yes, c);
            }
            self.p.take_action()
        }
    }

    #[test]
    fn a_vanished_phone_returns_to_the_list() {
        let s = snap(3);
        let c = ctx(&s);
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        let mut gone = snap(0);
        gone.generation = G + 1;
        rig.p.sync(&ctx(&gone));
        assert!(matches!(rig.p.screen, Screen::List));
    }

    #[test]
    fn connected_phone_offers_disconnect_and_held_offers_resume() {
        let mut s = snap(2);
        s.list.entries[0].connected = true;
        s.list.active = Some(s.list.entries[0].id);
        let c = ctx(&s);
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        assert_eq!(rig.targets(&c), vec![Target::Disconnect, Target::Forget, Target::Back]);
        let mut held = s.clone();
        held.list.entries[0].connected = false;
        held.list.active = None;
        held.list.held = true;
        let c = ctx(&held);
        assert_eq!(rig.targets(&c), vec![Target::Switch, Target::Resume, Target::Forget, Target::Back]);
        rig.show(&c);
        rig.tap(Target::Resume, &c);
        assert_eq!(rig.p.take_action().map(|a| a.kind), Some(ActionKind::Resume));
    }

    #[test]
    fn a_linked_phone_that_is_not_the_active_one_offers_no_disconnect() {
        // Phone 1 projects; phone 2 only has a Bluetooth link.
        let mut s = snap(2);
        s.list.active = Some(s.list.entries[0].id);
        s.list.entries[0].connected = true;
        s.list.entries[1].connected = true;
        let c = ctx(&s);
        let mut rig = Rig::new();
        rig.show(&c);
        rig.tap(Target::Phone(1), &c);
        assert_eq!(rig.targets(&c), vec![Target::Switch, Target::Forget, Target::Back]);
        // The active phone itself cannot be switched to.
        let mut rig = Rig::new();
        to_detail(&mut rig, &c);
        assert_eq!(rig.targets(&c), vec![Target::Disconnect, Target::Forget, Target::Back]);
    }

    #[test]
    fn pairing_is_offered_only_when_idle_and_shows_the_bluetooth_name() {
        let s = snap(1);
        let mut idle = ctx(&s);
        let rig = Rig::new();
        let pair = |c: &Ctx| rig.p.view(c).lines.into_iter().find(|l| l.bounds == PAIR);
        let line = pair(&idle).expect("idle row");
        assert_eq!((line.label.as_str(), line.value.as_str(), line.target), ("Pair new phone", "CatPlay", None));
        idle.pairing_window = Some(false);
        assert_eq!(pair(&idle).unwrap().target, Some(Target::Pair));
        idle.pairing_window = Some(true);
        let open = pair(&idle).unwrap();
        assert_eq!((open.label.as_str(), open.value.as_str(), open.target), ("Pairing open", "CatPlay", None));
        let in_session = Ctx { idle: false, ..ctx(&s) };
        assert!(pair(&in_session).is_none());
    }

    #[test]
    fn kernel_pairing_window_opens_from_the_picker() {
        let s = snap(1);
        let c = Ctx {
            pairing_window: Some(false),
            ..ctx(&s)
        };
        let mut rig = Rig::new();
        rig.show(&c);
        assert_eq!(rig.tap(Target::Pair, &c), Outcome::OpenPairing);
    }

    #[test]
    fn connecting_and_connected_states_are_shown() {
        let mut s = snap(3);
        s.list.entries[0].connected = true;
        s.list.switching = Some(s.list.entries[1].id);
        s.list.active = Some(s.list.entries[2].id);
        let c = Ctx {
            phone: PhoneState::Connecting,
            ..ctx(&s)
        };
        let v = Picker::new().view(&c);
        let values: Vec<_> = v.lines.iter().filter(|l| matches!(l.target, Some(Target::Phone(_)))).map(|l| l.value.as_str()).collect();
        assert_eq!(values, vec!["Connected", "Connecting", "Connecting"]);
    }

    #[test]
    fn unnamed_phones_get_generic_labels_and_debug_hides_names() {
        let mut s = snap(2);
        s.list.entries[0].name = None;
        s.list.entries[1].name = Some("PrivateName".into());
        let v = Picker::new().view(&ctx(&s));
        assert!(v.lines.iter().any(|l| l.label == "Phone 1"));
        assert!(!format!("{v:?} {:?}", v.lines).contains("PrivateName"));
    }

    fn unavailable(held: bool, linked: bool) -> Snapshot {
        let mut s = snap(0);
        s.list.bonds_unavailable = true;
        s.list.held = held;
        s.list.linked = linked;
        s
    }

    #[test]
    fn without_a_bond_database_no_phone_is_offered_but_disconnect_and_resume_stay() {
        let s = unavailable(false, true);
        let c = ctx(&s);
        let v = Picker::new().view(&c);
        assert!(v.lines.iter().any(|l| l.label == "Paired phones unavailable"));
        assert!(!v.lines.iter().any(|l| l.label == "No paired phones"));
        let mut rig = Rig::new();
        assert_eq!(rig.targets(&c), vec![Target::Disconnect, Target::Back]);
        rig.show(&c);
        rig.tap(Target::Disconnect, &c);
        let action = rig.p.take_action().expect("disconnect");
        assert_eq!((action.kind, action.id, action.generation), (ActionKind::Disconnect, None, G));

        let s = unavailable(true, true);
        let c = ctx(&s);
        let mut rig = Rig::new();
        assert_eq!(rig.targets(&c), vec![Target::Resume, Target::Back]);
        rig.show(&c);
        rig.tap(Target::Resume, &c);
        assert_eq!(rig.p.take_action().map(|a| (a.kind, a.id)), Some((ActionKind::Resume, None)));

        // Nothing linked and nothing held: only pairing and Back.
        let s = unavailable(false, false);
        let c = Ctx { pairing_window: Some(false), ..ctx(&s) };
        assert_eq!(Rig::new().targets(&c), vec![Target::Pair, Target::Back]);
    }

    #[test]
    fn every_screen_fits_800x480_without_overlap() {
        use super::super::layout::Geometry;
        let g = Geometry::new(800, 480, 0, 0, 800, 480).unwrap();
        let mut held = snap(8);
        held.list.held = true;
        held.list.notice = Some(crate::phone_picker::Notice::Stale);
        let mut unavailable = snap(0);
        unavailable.list.bonds_unavailable = true;
        unavailable.list.linked = true;
        for s in [snap(0), snap(1), snap(8), held, unavailable] {
            for idle in [true, false] {
                let c = Ctx { idle, pairing_window: Some(false), ..ctx(&s) };
                let mut rig = Rig::new();
                let mut screens = vec![rig.p.view(&c)];
                if !s.list.entries.is_empty() {
                    rig.show(&c);
                    rig.press(Input::Select, &c);
                    screens.push(rig.p.view(&c));
                    for target in [Target::Switch, Target::Forget] {
                        rig.show(&c);
                        rig.tap(target, &c);
                        screens.push(rig.p.view(&c));
                        rig.show(&c);
                        rig.tap(Target::No, &c);
                    }
                }
                for v in screens {
                    for (i, a) in v.lines.iter().enumerate() {
                        let (x, y, w, h) = g.pixels(a.bounds).expect("inside the screen");
                        assert!(w >= 40 && h >= 20, "{a:?}");
                        for b in &v.lines[i + 1..] {
                            let (bx, by, bw, bh) = g.pixels(b.bounds).unwrap();
                            assert!(x + w <= bx || bx + bw <= x || y + h <= by || by + bh <= y, "{a:?} overlaps {b:?}");
                        }
                        if a.target.is_some() {
                            assert!(h >= 45, "touch target too small");
                        }
                    }
                }
            }
        }
    }
}
