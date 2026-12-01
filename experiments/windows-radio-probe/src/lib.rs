pub mod bluetooth_rfcomm;
pub mod model;
pub mod report;
pub mod wifi_direct;

pub use catplay_wifi_direct::lifecycle as wifi_direct_lifecycle;

use model::{ProbeMode, ProbeReport};

pub fn build_offline_report() -> ProbeReport {
    let mut checks = Vec::new();
    checks.extend(wifi_direct::offline_checks());
    checks.extend(bluetooth_rfcomm::offline_checks());
    ProbeReport::new(ProbeMode::Offline, platform_string(), checks)
        .note("Offline mode: no WinRT calls were made, no radios were changed, no devices were accessed.")
        .note("Live mode (--live-probe) is explicit opt-in and only performs read/create probes; it does not start advertisement, does not pair, and does not bind RFCOMM listeners.")
}

pub fn build_live_report() -> ProbeReport {
    let mut checks = Vec::new();
    checks.extend(wifi_direct::offline_checks());
    checks.extend(bluetooth_rfcomm::offline_checks());
    checks.extend(wifi_direct::live_checks());
    checks.extend(bluetooth_rfcomm::live_checks());
    ProbeReport::new(ProbeMode::LiveOptIn, platform_string(), checks)
        .note("Live mode was explicitly requested. Probe performed read/create-only checks; it did not start Wi-Fi Direct advertisement, did not enable Mobile Hotspot, and did not advertise RFCOMM services.")
}

pub fn platform_string() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Status;

    #[test]
    fn offline_report_has_expected_areas() {
        let report = build_offline_report();
        assert!(report.checks.iter().any(|c| c.area == "wifi-direct"));
        assert!(report.checks.iter().any(|c| c.area == "bluetooth-rfcomm"));
        assert!(report.checks.iter().all(|c| c.status != Status::Observed));
        assert!(report.checks.iter().all(|c| c.status != Status::NotObserved));
    }

    #[test]
    fn offline_report_includes_key_limitations() {
        let report = build_offline_report();
        let ids: Vec<_> = report.checks.iter().map(|c| c.id).collect();
        assert!(ids.contains(&"wifi-direct-mobile-hotspot-conflict"));
        assert!(ids.contains(&"wifi-direct-no-channel-band-control"));
        assert!(ids.contains(&"bt-rfcomm-sdp-raw-attributes"));
    }
}
