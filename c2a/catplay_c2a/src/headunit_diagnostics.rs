//! Privacy-bounded head-unit capabilities observed from the real CarPlay /info.
//!
//! Separate from the fixed status-v1 contract. No raw HID descriptors, UUIDs,
//! pairing identity, vehicle sensor readings, OEM icons or device identifiers.
//! A capability advertised by the car does **not** prove a live sensor value.
use catplay_carplay::msg::{ControllerFeature, Display, DisplayFeature, InfoMessageResponse, PrimaryInputDevice};
use serde::Serialize;

const MAX_DISPLAYS: usize = 4;
const MAX_HID_COUNT: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ControllerCapabilities {
    pub alt_screen: bool,
    pub hevc: bool,
    pub view_areas: bool,
    pub corner_masks: bool,
    pub vehicle_state_protocol: bool,
    pub session_management: bool,
}
impl ControllerCapabilities {
    pub fn from_enabled(features: &[ControllerFeature]) -> Self {
        Self {
            alt_screen: features.contains(&ControllerFeature::AltScreen),
            hevc: features.contains(&ControllerFeature::Hevc),
            view_areas: features.contains(&ControllerFeature::ViewAreas),
            corner_masks: features.contains(&ControllerFeature::CornerMasks),
            vehicle_state_protocol: features.contains(&ControllerFeature::VehicleStateProtocol),
            session_management: features.contains(&ControllerFeature::SessionManagement),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct InputCapabilities {
    pub knob: bool,
    pub low_fidelity_touch: bool,
    pub high_fidelity_touch: bool,
    pub touchpad: bool,
    /// Fixed enum only. A HID descriptor containing a gesture usage does not
    /// establish that gestures are being delivered in this CarPlay session.
    pub primary_input_device: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DisplayCapabilities {
    pub width_px: Option<u32>,
    pub height_px: Option<u32>,
    pub max_fps: Option<u32>,
    pub input: InputCapabilities,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HeadUnitDiagnosticsV1 {
    pub schema_version: u8,
    /// Capture time of actual car /info, not the time a browser polls.
    pub car_observed_at: String,
    pub displays: Vec<DisplayCapabilities>,
    pub displays_truncated: bool,
    pub hid_devices_count: u8,
    pub hid_devices_truncated: bool,
    /// Features enabled by the car during its SETUP, before phone negotiation.
    pub car_enabled: ControllerCapabilities,
    /// None until an actual iPhone feature negotiation has occurred.
    pub phone_negotiated: Option<ControllerCapabilities>,
}

fn display_capabilities(display: &Display) -> DisplayCapabilities {
    let input = InputCapabilities {
        knob: display.features.contains(DisplayFeature::KNOBS),
        low_fidelity_touch: display.features.contains(DisplayFeature::LOWFI_TOUCH),
        high_fidelity_touch: display.features.contains(DisplayFeature::HIGHFI_TOUCH),
        touchpad: display.features.contains(DisplayFeature::TOUCHPAD),
        primary_input_device: display.primary_input_device.as_ref().map(|v| match v {
            PrimaryInputDevice::Unknown => "unknown",
            PrimaryInputDevice::TouchScreen => "touch_screen",
            PrimaryInputDevice::Touchpad => "touchpad",
            PrimaryInputDevice::Knob => "knob",
        }),
    };
    DisplayCapabilities {
        width_px: (1..=16384)
            .contains(&display.width_pixels)
            .then_some(display.width_pixels),
        height_px: (1..=16384)
            .contains(&display.height_pixels)
            .then_some(display.height_pixels),
        max_fps: display.max_fps.filter(|fps| (1..=240).contains(fps)),
        input,
    }
}
impl HeadUnitDiagnosticsV1 {
    pub fn from_car_info(car: &InfoMessageResponse, car_enabled: &[ControllerFeature], observed_at: String) -> Self {
        Self::from_parts(&car.displays, car.hid_devices.len(), car_enabled, observed_at)
    }
    fn from_parts(displays: &[Display], hid_count: usize, car_enabled: &[ControllerFeature], observed_at: String) -> Self {
        Self {
            schema_version: 1,
            car_observed_at: observed_at,
            displays: displays
                .iter()
                .take(MAX_DISPLAYS)
                .map(display_capabilities)
                .collect(),
            displays_truncated: displays.len() > MAX_DISPLAYS,
            hid_devices_count: hid_count.min(MAX_HID_COUNT) as u8,
            hid_devices_truncated: hid_count > MAX_HID_COUNT,
            car_enabled: ControllerCapabilities::from_enabled(car_enabled),
            phone_negotiated: None,
        }
    }
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn display() -> Display {
        Display {
            edid: None,
            features: DisplayFeature::KNOBS | DisplayFeature::HIGHFI_TOUCH,
            max_fps: Some(60),
            height_pixels: 480,
            width_pixels: 800,
            height_physical: 87,
            width_physical: 145,
            uuid: "SENSITIVE_DISPLAY_UUID".to_string(),
            primary_input_device: Some(PrimaryInputDevice::TouchScreen),
            uid: Some("SENSITIVE_UID".to_string()),
            properties: Some(vec!["SENSITIVE_LABEL".to_string()]),
            stream_type: None,
            initial_url: Some("SENSITIVE_URL".to_string()),
            zoom_factor: None,
            initial_view_area: None,
            view_areas: None,
            adjacent_view_areas: None,
            view_area_transition_control: None,
            corner_masks: None,
        }
    }
    #[test]
    fn sanitize_car_capabilities_and_hide_identifiers() {
        let value = HeadUnitDiagnosticsV1::from_parts(
            &[display()],
            12,
            &[ControllerFeature::AltScreen, ControllerFeature::VehicleStateProtocol],
            "2026-11-23T00:00:00Z".to_string(),
        );
        assert_eq!(value.displays[0].width_px, Some(800));
        assert_eq!(value.displays[0].input.primary_input_device, Some("touch_screen"));
        assert!(value.displays[0].input.knob);
        assert!(value.displays[0].input.high_fidelity_touch);
        assert!(!value.displays[0].input.touchpad);
        assert!(value.car_enabled.alt_screen);
        assert!(value.car_enabled.vehicle_state_protocol); // capability, not sensor reading
        assert_eq!(value.phone_negotiated, None);
        let json = value.to_json().unwrap();
        assert!(!json.contains("SENSITIVE"));
        assert!(!json.contains("descriptor"));
        assert!(!json.contains("uuid"));
        assert!(json.len() < 2048);
    }
    #[test]
    fn invalid_dimensions_are_unknown_and_lists_are_bounded() {
        let mut bad = display();
        bad.width_pixels = 0;
        bad.height_pixels = 65535;
        bad.max_fps = Some(500);
        let many = vec![bad; 8];
        let value = HeadUnitDiagnosticsV1::from_parts(&many, 999, &[], "2026-11-23T00:00:00Z".to_string());
        assert_eq!(value.displays.len(), 4);
        assert!(value.displays_truncated);
        assert!(value.hid_devices_truncated);
        assert_eq!(value.hid_devices_count, 64);
        assert_eq!(value.displays[0].width_px, None);
        assert_eq!(value.displays[0].height_px, None);
        assert_eq!(value.displays[0].max_fps, None);
    }
    #[test]
    fn input_support_does_not_imply_phone_negotiated_it() {
        let mut value = HeadUnitDiagnosticsV1::from_parts(
            &[display()],
            0,
            &[ControllerFeature::AltScreen, ControllerFeature::Hevc],
            "2026-11-23T00:00:00Z".to_string(),
        );
        assert!(value.car_enabled.hevc);
        assert!(value.phone_negotiated.is_none());
        value.phone_negotiated = Some(ControllerCapabilities::from_enabled(&[ControllerFeature::AltScreen]));
        assert!(!value.phone_negotiated.unwrap().hevc);
    }
}
