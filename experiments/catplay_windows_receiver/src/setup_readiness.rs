//! Pure, platform-independent readiness plan for the setup dialog. Building a
//! plan never enumerates a radio/adapter, reads a listener table, or changes
//! network state. Only an explicit Start may perform the remaining live checks
//! and AP setup.

/// Mode-specific readiness decisions for the setup dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModeReadiness {
    pub(crate) summary: &'static str,
    /// Check-specific line recorded after the signer line when the mode's
    /// read-only preflight has already validated its selector.
    pub(crate) selector_line: Option<&'static str>,
    pub(crate) live_start_note: Option<&'static str>,
    pub(crate) listener: ReadinessListener,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadinessListener {
    /// Existing LAN: a read-only OS listener table probe may run.
    ProbeLan,
    /// Managed hotspot: no AP address exists until Start, so do not probe,
    /// bind, or reserve the port during readiness.
    ManagedApRequiresStart,
}

pub(crate) fn mode_readiness(managed_hotspot: bool) -> ModeReadiness {
    if managed_hotspot {
        ModeReadiness {
            summary: "Hotspot: no active Wi-Fi Direct GO; interface selector validated read-only against enumerated virtual adapters; AP/driver start requires Start.",
            selector_line: Some("Interface selector: OK (validated read-only against enumerated virtual adapters; no radio activation)."),
            live_start_note: Some("Phone pairing and AP association require live Start; no radio activation attempted."),
            listener: ReadinessListener::ManagedApRequiresStart,
        }
    } else {
        ModeReadiness {
            summary: "WLAN: OK (selected interface/SSID snapshot read).",
            selector_line: None,
            live_start_note: None,
            listener: ReadinessListener::ProbeLan,
        }
    }
}

/// Insert the mode's Check-specific lines immediately after the signer line
/// (index 3) in report order: selector validation then the live-start note.
/// Returns true when the mode short-circuits Check after these details.
pub(crate) fn apply_mode_check_details(report: &mut Vec<String>, mode: &ModeReadiness) -> bool {
    let mut insert_at = 3;
    if let Some(selector) = mode.selector_line {
        report.insert(insert_at, selector.to_owned());
        insert_at += 1;
    }
    if let Some(note) = mode.live_start_note {
        report.insert(insert_at, note.to_owned());
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_readiness_is_noninvasive_and_mode_specific() {
        // Existing LAN keeps its LAN readiness summary and read-only listener probe.
        let lan = mode_readiness(false);
        assert!(lan.summary.starts_with("WLAN: OK"));
        assert_eq!(lan.selector_line, None);
        assert_eq!(lan.live_start_note, None);
        assert_eq!(lan.listener, ReadinessListener::ProbeLan);

        // Managed hotspot neither probes the LAN listener nor starts the AP:
        // selector validation and the live-start note are explicit and no
        // radio action is attempted.
        let hotspot = mode_readiness(true);
        assert!(hotspot.summary.starts_with("Hotspot: no active Wi-Fi Direct GO"));
        assert!(hotspot.summary.contains("requires Start"));
        let selector = hotspot.selector_line.expect("hotspot selector status");
        assert!(selector.starts_with("Interface selector: OK"));
        assert!(selector.contains("no radio activation"));
        let note = hotspot.live_start_note.expect("hotspot readiness note");
        assert!(note.contains("no radio activation attempted"));
        assert_eq!(hotspot.listener, ReadinessListener::ManagedApRequiresStart);
    }

    #[test]
    fn hotspot_check_details_keep_selector_and_live_note_order() {
        let base = vec![
            "Readiness checks (non-invasive; no radio/network changes, no microphone capture, no port reservation):".to_string(),
            "Hotspot: no active Wi-Fi Direct GO; interface selector validated read-only against enumerated virtual adapters; AP/driver start requires Start.".to_string(),
            "Local signer: OK (MFi credentials readable).".to_string(),
            "Audio output: unknown (non-Windows build)".to_string(),
            "Video backend: unknown (non-Windows build)".to_string(),
            "Listener: scoped AP address and port availability require live Start.".to_string(),
            "State directory: fixture".to_string(),
            "No radio/network changes were made and no microphone was captured.".to_string(),
        ];

        let hotspot = mode_readiness(true);
        let mut report = base.clone();
        assert!(apply_mode_check_details(&mut report, &hotspot));
        assert_eq!(report.len(), base.len() + 2);
        assert_eq!(&report[..3], &base[..3]);
        assert_eq!(report[3], hotspot.selector_line.unwrap());
        assert_eq!(report[4], hotspot.live_start_note.unwrap());
        assert_eq!(&report[5..], &base[3..]);

        let lan = mode_readiness(false);
        let mut lan_report = base.clone();
        assert!(!apply_mode_check_details(&mut lan_report, &lan));
        assert_eq!(lan_report, base);
    }
}
