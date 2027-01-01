// Read-only UI view model. No phone identifiers, invented telemetry, or side effects.
use super::{
    layout::{BACK, ROWS, Rect, Target},
    menu::Page,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Unknown,
    Unavailable,
    Inactive,
    Ready,
}
impl Availability {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Unavailable => "Unavailable",
            Self::Inactive => "Inactive",
            Self::Ready => "Ready",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneState {
    Unknown,
    Disconnected,
    Connecting,
    Connected,
}
impl PhoneState {
    pub(crate) fn from_link(link: crate::status::LinkState) -> Self {
        use crate::status::LinkState;
        match link {
            LinkState::Connected => Self::Connected,
            LinkState::Connecting => Self::Connecting,
            LinkState::Disconnected => Self::Disconnected,
            _ => Self::Unknown,
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Disconnected => "Not connected",
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub phone: PhoneState,
    pub bluetooth: Availability,
    pub wifi: Availability,
    pub projection: Availability,
    pub vehicle_data: Availability,
    pub kernel_pairing_window: Option<bool>,
    /// The phone picker is reachable from the Connections page.
    pub phones_available: bool,
    /// An idle clip can be previewed from the About page.
    pub preview_available: bool,
    /// `Some` offers the layout designer on the About page, showing the name of
    /// the applied preset. `None` unless the opt-in flag is set.
    pub layout_designer: Option<&'static str>,
}
impl Default for Status {
    fn default() -> Self {
        Self {
            phone: PhoneState::Unknown,
            bluetooth: Availability::Unknown,
            wifi: Availability::Unknown,
            projection: Availability::Unknown,
            vehicle_data: Availability::Unknown,
            kernel_pairing_window: None,
            phones_available: false,
            preview_available: false,
            layout_designer: None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Title,
    Normal,
    Muted,
    Focus,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line {
    pub bounds: Rect,
    pub label: &'static str,
    pub value: &'static str,
    pub tone: Tone,
    pub target: Option<Target>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub page: Page,
    pub lines: [Option<Line>; 6],
}
fn text(bounds: Rect, label: &'static str, value: &'static str, tone: Tone) -> Line {
    Line {
        bounds,
        label,
        value,
        tone,
        target: None,
    }
}
const HEADER: Rect = Rect {
    x: 60,
    y: 40,
    w: 880,
    h: 140,
};
const FOOTER: Rect = Rect {
    x: 60,
    y: 880,
    w: 880,
    h: 80,
};
pub const DETAIL: [Rect; 4] = [
    Rect {
        x: 60,
        y: 220,
        w: 880,
        h: 120,
    },
    Rect {
        x: 60,
        y: 350,
        w: 880,
        h: 120,
    },
    Rect {
        x: 60,
        y: 480,
        w: 880,
        h: 120,
    },
    Rect {
        x: 60,
        y: 610,
        w: 880,
        h: 120,
    },
];
impl View {
    pub fn new(page: Page, focus: usize, s: Status) -> Self {
        let title = match page {
            Page::Home => "CatPlay",
            Page::Connections => "Connections",
            Page::Diagnostics => "Diagnostics",
            Page::About => "About",
        };
        let mut lines = [None; 6];
        lines[0] = Some(text(HEADER, title, "", Tone::Title));
        match page {
            Page::Home => {
                for (i, (label, value)) in [
                    ("Connections", s.phone.label()),
                    ("Diagnostics", "Device status"),
                    ("About", "CatPlay"),
                ]
                .into_iter()
                .enumerate()
                {
                    lines[i + 1] = Some(Line {
                        bounds: ROWS[i],
                        label,
                        value,
                        tone: if focus == i { Tone::Focus } else { Tone::Normal },
                        target: Some(Target::Row(i)),
                    });
                }
                lines[5] = Some(text(FOOTER, "Select a page", "", Tone::Muted));
            }
            Page::Connections => {
                let phone_value = match (s.phones_available, s.phone) {
                    (true, PhoneState::Connected) => "Connected - tap to switch",
                    (true, _) => "Not connected - tap to choose",
                    (false, phone) => phone.label(),
                };
                for (i, (label, value)) in [
                    ("Phone", phone_value),
                    ("Pairing agent", s.bluetooth.label()),
                    ("Wi-Fi", s.wifi.label()),
                    ("Projection", s.projection.label()),
                ]
                .into_iter()
                .enumerate()
                {
                    lines[i + 1] = Some(text(DETAIL[i], label, value, Tone::Normal));
                }
                if s.phones_available {
                    lines[1] = Some(Line {
                        target: None,
                        tone: if focus == 0 { Tone::Focus } else { Tone::Normal },
                        ..lines[1].unwrap_or(text(DETAIL[0], "Phone", "", Tone::Normal))
                    });
                }
                if let Some(open) = s.kernel_pairing_window {
                    lines[4] = Some(text(DETAIL[3],
                        if open { "Pairing open" } else { "Pair new phone" },
                        if open { "Use Bluetooth settings" } else { "Select or tap" },
                        if open { Tone::Normal } else { Tone::Focus }));
                }
            }
            Page::Diagnostics => {
                for (i, (label, value)) in [
                    ("Projection", s.projection.label()),
                    ("Vehicle data", s.vehicle_data.label()),
                    ("Pairing agent", s.bluetooth.label()),
                    ("Wi-Fi", s.wifi.label()),
                ]
                .into_iter()
                .enumerate()
                {
                    lines[i + 1] = Some(text(DETAIL[i], label, value, Tone::Normal));
                }
            }
            Page::About => {
                lines[1] = Some(text(DETAIL[0], "CatPlay", "Native dashboard", Tone::Normal));
                lines[2] = Some(text(DETAIL[1], "Local display", "Read-only", Tone::Normal));
                // With the designer offered, the knob moves through designer,
                // preview (if any) and Back.
                let designer = s.layout_designer.is_some();
                let tone = |item| if !designer || focus == item { Tone::Focus } else { Tone::Normal };
                if let Some(preset) = s.layout_designer {
                    lines[3] = Some(text(DETAIL[2], "Layout designer", preset, tone(0)));
                }
                if s.preview_available {
                    lines[4] = Some(text(DETAIL[3], "Preview animation", "Select or tap", tone(usize::from(designer))));
                }
            }
        }
        if page != Page::Home {
            lines[5] = Some(Line {
                bounds: BACK,
                label: "Back",
                value: "",
                tone: if (page == Page::Connections && s.phones_available && focus == 0)
                    || (page == Page::About
                        && match s.layout_designer {
                            Some(_) => focus < 1 + usize::from(s.preview_available),
                            None => s.preview_available,
                        })
                {
                    Tone::Normal
                } else {
                    Tone::Focus
                },
                target: Some(Target::Back),
            });
        }
        Self { page, lines }
    }
}
#[cfg(test)]
mod tests {
    use super::super::layout::{self, Geometry};
    use super::*;
    #[test]
    fn all_interactive_rows_match_hit_regions() {
        for page in [Page::Home, Page::Connections, Page::Diagnostics, Page::About] {
            let view = View::new(page, 1, Status::default());
            let g = Geometry::new(800, 480, 0, 0, 800, 480).unwrap();
            for line in view.lines.into_iter().flatten() {
                assert!(g.pixels(line.bounds).is_some());
                let x = line.bounds.x + line.bounds.w / 2;
                let y = line.bounds.y + line.bounds.h / 2;
                assert_eq!(layout::hit(page, x, y), line.target);
            }
            let lines: Vec<_> = view.lines.into_iter().flatten().collect();
            for (i, a) in lines.iter().enumerate() {
                for b in &lines[i + 1..] {
                    let a = a.bounds;
                    let b = b.bounds;
                    assert!(a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y);
                }
            }
        }
    }
    #[test]
    fn missing_data_does_not_imply_connection_or_ready() {
        let v = View::new(Page::Connections, 0, Status::default());
        for line in v.lines[1..5].iter().flatten() {
            assert_eq!(line.value, "Unknown");
        }
        let mut s = Status::default();
        s.phone = PhoneState::Disconnected;
        s.wifi = Availability::Ready;
        let v = View::new(Page::Connections, 0, s);
        assert_eq!(v.lines[1].unwrap().value, "Not connected");
        assert_eq!(v.lines[3].unwrap().value, "Ready");
    }
    #[test]
    fn only_visible_status_affects_redraw() {
        let s = Status::default();
        let mut t = s;
        t.wifi = Availability::Ready;
        assert_eq!(View::new(Page::Home, 0, s), View::new(Page::Home, 0, t));
        assert_ne!(View::new(Page::Connections, 0, s), View::new(Page::Connections, 0, t));
        assert_ne!(View::new(Page::Home, 0, s), View::new(Page::Home, 1, s));
    }
}
