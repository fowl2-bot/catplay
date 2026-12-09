use crate::MediaButton;

/// Compact receiver control requests covered by issue #729's offline backend slice.
///
/// This models only the selected control surface; it does not invent playback
/// state, now-playing metadata, or device-side effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTransportControl {
    Play,
    Pause,
    PlayPause,
    NextTrack,
    PreviousTrack,
    VolumeUp,
    VolumeDown,
    Mute,
    DeviceSelection,
    AudioFocus,
}

/// Why a control cannot be routed by this offline HID transport slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTransportUnsupported {
    /// No negotiated HID/media-button mapping exists in this slice.
    NoHidMapping,
}

/// Typed routing result for a requested control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTransportRoute {
    /// Supported by the existing media-buttons HID report surface.
    HidMediaButton(MediaButton),
    /// Recognized but not supported by this slice.
    Unsupported(MediaTransportUnsupported),
}

impl MediaTransportControl {
    /// Route a control to the existing supported HID surface when available.
    ///
    /// Supported controls map to `MediaButton` values already carried by
    /// `MediaButtonsReport`. Unsupported controls are returned explicitly so
    /// callers do not confuse "not wired" with "sent".
    pub const fn route(self) -> MediaTransportRoute {
        match self {
            Self::Play => MediaTransportRoute::HidMediaButton(MediaButton::Play),
            Self::Pause => MediaTransportRoute::HidMediaButton(MediaButton::Pause),
            Self::PlayPause => MediaTransportRoute::HidMediaButton(MediaButton::PlayPause),
            Self::NextTrack => MediaTransportRoute::HidMediaButton(MediaButton::NextTrack),
            Self::PreviousTrack => MediaTransportRoute::HidMediaButton(MediaButton::PrevTrack),
            Self::VolumeUp | Self::VolumeDown | Self::Mute | Self::DeviceSelection | Self::AudioFocus => {
                MediaTransportRoute::Unsupported(MediaTransportUnsupported::NoHidMapping)
            }
        }
    }

    /// Stable name for logs/tests/UI-free diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::PlayPause => "play_pause",
            Self::NextTrack => "next_track",
            Self::PreviousTrack => "previous_track",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::Mute => "mute",
            Self::DeviceSelection => "device_selection",
            Self::AudioFocus => "audio_focus",
        }
    }
}

impl MediaTransportRoute {
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::HidMediaButton(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaButtonsReport;

    #[test]
    fn preferred_transport_controls_route_to_existing_hid_buttons() {
        assert_eq!(
            MediaTransportControl::PlayPause.route(),
            MediaTransportRoute::HidMediaButton(MediaButton::PlayPause)
        );
        assert_eq!(
            MediaTransportControl::NextTrack.route(),
            MediaTransportRoute::HidMediaButton(MediaButton::NextTrack)
        );
        assert_eq!(
            MediaTransportControl::PreviousTrack.route(),
            MediaTransportRoute::HidMediaButton(MediaButton::PrevTrack)
        );
    }

    #[test]
    fn play_and_pause_are_supported_distinctly() {
        assert_eq!(
            MediaTransportControl::Play.route(),
            MediaTransportRoute::HidMediaButton(MediaButton::Play)
        );
        assert_eq!(
            MediaTransportControl::Pause.route(),
            MediaTransportRoute::HidMediaButton(MediaButton::Pause)
        );
        assert_ne!(MediaTransportControl::Play.route(), MediaTransportControl::Pause.route());
    }

    #[test]
    fn unsupported_controls_are_explicit_and_not_mapped_to_hid() {
        for control in [
            MediaTransportControl::VolumeUp,
            MediaTransportControl::VolumeDown,
            MediaTransportControl::Mute,
            MediaTransportControl::DeviceSelection,
            MediaTransportControl::AudioFocus,
        ] {
            assert_eq!(
                control.route(),
                MediaTransportRoute::Unsupported(MediaTransportUnsupported::NoHidMapping),
                "{} should be explicitly unsupported",
                control.name()
            );
            assert!(!control.route().is_supported());
        }
    }

    #[test]
    fn supported_routes_produce_expected_media_button_report_bytes() {
        let route = MediaTransportControl::NextTrack.route();
        match route {
            MediaTransportRoute::HidMediaButton(button) => {
                assert_eq!(MediaButtonsReport::new(button).to_bytes(), [4]);
                assert_eq!(MediaButtonsReport::new(MediaButton::None).to_bytes(), [0]);
            }
            MediaTransportRoute::Unsupported(_) => panic!("next track must be supported"),
        }
    }

    #[test]
    fn control_names_are_stable_for_diagnostics() {
        assert_eq!(MediaTransportControl::PlayPause.name(), "play_pause");
        assert_eq!(MediaTransportControl::VolumeUp.name(), "volume_up");
        assert_eq!(MediaTransportControl::DeviceSelection.name(), "device_selection");
    }
}
