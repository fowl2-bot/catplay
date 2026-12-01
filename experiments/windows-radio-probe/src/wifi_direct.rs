use crate::model::{Check, Status};

pub fn offline_checks() -> Vec<Check> {
    vec![
        Check::new(
            "wifi-direct-advertisement-publisher",
            "wifi-direct",
            "WiFiDirectAdvertisementPublisher exists for Wi-Fi Direct GO advertisement",
            Status::Documented,
            "Public WinRT API can publish a Wi-Fi Direct advertisement from a Windows app.",
        )
        .detail("API: Windows.Devices.WiFiDirect.WiFiDirectAdvertisementPublisher.")
        .detail("Relevant members: Advertisement, Status, Start(), Stop(), StatusChanged.")
        .detail("This is the public entry point for advertising a Wi-Fi Direct group owner; it does not by itself prove a CarPlay-compatible wireless setup.")
        .doc(
            "WiFiDirectAdvertisementPublisher Class",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisementpublisher?view=winrt-26100",
        )
        .doc(
            "Wi-Fi Direct sample",
            "https://learn.microsoft.com/en-us/samples/microsoft/windows-universal-samples/wifidirect/",
        ),
        Check::new(
            "wifi-direct-legacy-settings",
            "wifi-direct",
            "Legacy soft AP settings expose SSID/passphrase for non-Wi-Fi Direct clients",
            Status::Conditional,
            "WiFiDirectLegacySettings can enable legacy mode and set SSID/passphrase, but behavior is constrained.",
        )
        .detail("API: WiFiDirectAdvertisement.LegacySettings -> WiFiDirectLegacySettings { IsEnabled, Ssid, Passphrase }.")
        .detail("Legacy mode is intended for devices that do not support Wi-Fi Direct; Microsoft documents it as not a general-purpose Wi-Fi access point.")
        .detail("SSID defaults to a random DIRECT-* string; passphrase defaults to a random alphanumeric string; both can be changed.")
        .detail("IsAutonomousGroupOwnerEnabled must be enabled for legacy GO behavior in the sample pattern.")
        .doc(
            "WiFiDirectLegacySettings Class",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectlegacysettings?view=winrt-26100",
        )
        .doc(
            "WiFiDirectAdvertisement.IsAutonomousGroupOwnerEnabled",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisement.isautonomousgroupownerenabled?view=winrt-26100",
        ),
        Check::new(
            "wifi-direct-mobile-hotspot-conflict",
            "wifi-direct",
            "Mobile Hotspot conflicts with Wi-Fi Direct legacy/GO operation",
            Status::Conditional,
            "Microsoft documents Mobile Hotspot and Wi-Fi Direct as mutually incompatible; Mobile Hotspot takes precedence.",
        )
        .detail("Windows 10, version 1607+ Mobile Hotspot can cause WiFiDirectLegacySettings functionality to stop working if started after the GO role.")
        .detail("A feasibility probe must detect/report this conflict before any live opt-in action.")
        .doc(
            "WiFiDirectLegacySettings remarks (Mobile Hotspot precedence)",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectlegacysettings?view=winrt-26100",
        )
        .doc(
            "WiFiDirectAdvertisementPublisher remarks (Mobile Hotspot precedence)",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisementpublisher?view=winrt-26100",
        ),
        Check::new(
            "wifi-direct-no-channel-band-control",
            "wifi-direct",
            "No public app API to force Wi-Fi Direct channel or band",
            Status::Unsupported,
            "Public UWP/WinRT Wi-Fi Direct APIs do not expose channel or 2.4GHz/5GHz band selection for advertisement/publisher.",
        )
        .detail("Channel/band selection is made by Windows Wi-Fi stack/driver/firmware within regulatory constraints.")
        .detail("This is a material limitation for CarPlay-style interoperability testing: the app cannot pin band/channel to match iPhone expectations.")
        .detail("Legacy mode may tend toward 2.4GHz for compatibility, but this is not a documented guarantee and not app-controllable.")
        .doc(
            "WiFiDirectAdvertisementPublisher Class (no channel/band property)",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisementpublisher?view=winrt-26100",
        )
        .doc(
            "WiFiDirectAdvertisement Class (no channel/band property)",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisement?view=winrt-26100",
        ),
        Check::new(
            "wifi-direct-observed-channel-reporting",
            "wifi-direct",
            "Observed channel can be reported best-effort after start when supported",
            Status::Conditional,
            "Channel pinning is unsupported, but the lifecycle reports actual observed channel/frequency when platform APIs expose it.",
        )
        .detail("The lifecycle does not require channel pinning and does not attempt to select channel/band.")
        .detail("On Windows, best-effort observation uses WlanQueryInterface(wlan_intf_opcode_channel_number) on WLAN interfaces; the result is reported as observed and may require correlation to the active Wi-Fi Direct GO interface.")
        .detail("If channel observation is unavailable, the lifecycle reports a clear not-observed note instead of fabricating a channel.")
        .doc(
            "WlanQueryInterface function (wlanapi.h)",
            "https://learn.microsoft.com/en-us/windows/win32/api/wlanapi/nf-wlanapi-wlanqueryinterface",
        ),
        Check::new(
            "wifi-direct-lifecycle-implementation",
            "wifi-direct",
            "WinRT legacy AP lifecycle implementation is present in feasibility probe crate",
            Status::Documented,
            "The probe crate includes a Windows lifecycle wrapper for WiFiDirectAdvertisementPublisher with state transitions, StatusChanged callbacks, adapter identification, cleanup, and observed-channel reporting.",
        )
        .detail("Reusable runtime library: catplay_wifi_direct::lifecycle (cfg(windows) implementation + cross-platform synthetic state machine).")
        .detail("Probe re-export: windows_radio_probe::wifi_direct_lifecycle.")
        .detail("No live radio activation is performed by synthetic tests; start() is explicit and documented as live radio action."),
        Check::new(
            "wifi-direct-no-hidden-ssid-control",
            "wifi-direct",
            "No public API to hide legacy SSID broadcast while legacy mode is enabled",
            Status::Unsupported,
            "Microsoft Q&A indicates there is no Wi-Fi Direct API to hide SSID while legacy mode remains enabled.",
        )
        .detail("If legacy mode is disabled, normal Wi-Fi scans are not expected to discover the device as a normal AP; but legacy clients then cannot connect by SSID/passphrase.")
        .detail("This is a secondary limitation for CarPlay feasibility; SSID visibility is usually acceptable in a lab.")
        .doc(
            "Microsoft Q&A: hide Wi-Fi Direct SSID",
            "https://learn.microsoft.com/en-us/answers/questions/1035363/is-there-a-way-to-hide-the-wifi-direct-ssid",
        ),
        Check::new(
            "wifi-direct-winrt-desktop-access",
            "wifi-direct",
            "WinRT Wi-Fi Direct APIs can be used from desktop apps with constraints",
            Status::Conditional,
            "Microsoft documents Wi-Fi Direct WinRT APIs for Windows 10+; desktop/classic apps can use some WinRT Wi-Fi Direct APIs.",
        )
        .detail("Classic desktop apps do not have UWP Package.appxmanifest device capabilities in the same way, but WinRT API access and radio/hardware support still matter.")
        .detail("A native probe should be packaged/executed as a Windows desktop app and report actual API availability/errors at runtime.")
        .detail("Older Native Wifi/WFD APIs (WFDOpenHandle, WFDOpenLegacySession) exist but are a different API surface; this probe targets public WinRT APIs for feasibility clarity.")
        .doc(
            "Wi-Fi Direct (Windows drivers/partner apps)",
            "https://learn.microsoft.com/en-us/windows-hardware/drivers/partnerapps/wi-fi-direct",
        )
        .doc(
            "Using the Wi-Fi Direct functions (Native Wifi)",
            "https://learn.microsoft.com/en-us/windows/win32/nativewifi/using-the-wi-fi-direct-api",
        ),
    ]
}

#[cfg(windows)]
pub fn live_checks() -> Vec<Check> {
    use windows::Devices::WiFiDirect::WiFiDirectAdvertisementPublisher;

    let mut checks = Vec::new();

    // Check 1: can we instantiate publisher?
    match std::panic::catch_unwind(|| WiFiDirectAdvertisementPublisher::new()) {
        Ok(Ok(publisher)) => {
            let status = publisher.Status();
            checks.push(
                Check::new(
                    "wifi-direct-live-publisher-create",
                    "wifi-direct-live",
                    "Create WiFiDirectAdvertisementPublisher",
                    Status::Observed,
                    "WiFiDirectAdvertisementPublisher was created successfully.",
                )
                .detail(format!("Initial status: {:?}", status)),
            );

            // Inspect legacy settings object shape without enabling/staring.
            let adv = publisher.Advertisement();
            match adv {
                Ok(adv) => {
                    let legacy = adv.LegacySettings();
                    match legacy {
                        Ok(ls) => {
                            let enabled = ls.IsEnabled().unwrap_or(false);
                            let ssid = ls.Ssid().map(|s| s.to_string()).unwrap_or_default();
                            checks.push(
                                Check::new(
                                    "wifi-direct-live-legacy-settings-read",
                                    "wifi-direct-live",
                                    "Read WiFiDirectLegacySettings object",
                                    Status::Observed,
                                    "Legacy settings object is accessible; no radio changes made.",
                                )
                                .detail(format!("Legacy IsEnabled={enabled}"))
                                .detail(format!("Legacy Ssid={ssid:?}"))
                                .detail("Probe did not set IsEnabled, did not set SSID/passphrase, and did not call Start()."),
                            );
                        }
                        Err(e) => checks.push(
                            Check::new(
                                "wifi-direct-live-legacy-settings-read",
                                "wifi-direct-live",
                                "Read WiFiDirectLegacySettings object",
                                Status::NotObserved,
                                "Legacy settings object was not accessible.",
                            )
                            .detail(format!("Error: {e}")),
                        ),
                    }

                    let ago = adv.IsAutonomousGroupOwnerEnabled().unwrap_or(false);
                    checks.push(
                        Check::new(
                            "wifi-direct-live-autonomous-go-read",
                            "wifi-direct-live",
                            "Read IsAutonomousGroupOwnerEnabled",
                            Status::Observed,
                            "Advertisement autonomous GO flag is readable; no radio changes made.",
                        )
                        .detail(format!("IsAutonomousGroupOwnerEnabled={ago}")),
                    );
                }
                Err(e) => checks.push(
                    Check::new(
                        "wifi-direct-live-advertisement-read",
                        "wifi-direct-live",
                        "Read advertisement object",
                        Status::NotObserved,
                        "Advertisement object was not accessible.",
                    )
                    .detail(format!("Error: {e}")),
                ),
            }
        }
        Ok(Err(e)) => checks.push(
            Check::new(
                "wifi-direct-live-publisher-create",
                "wifi-direct-live",
                "Create WiFiDirectAdvertisementPublisher",
                Status::NotObserved,
                "Failed to create WiFiDirectAdvertisementPublisher.",
            )
            .detail(format!("Error: {e}"))
            .detail("Common causes: unsupported Wi-Fi adapter/driver, Wi-Fi off, Mobile Hotspot active, or missing WinRT support."),
        ),
        Err(_) => checks.push(
            Check::new(
                "wifi-direct-live-publisher-create",
                "wifi-direct-live",
                "Create WiFiDirectAdvertisementPublisher",
                Status::NotObserved,
                "WiFiDirectAdvertisementPublisher creation panicked.",
            )
            .detail("The probe caught the panic; no further Wi-Fi Direct live checks were run."),
        ),
    }

    checks
}

#[cfg(not(windows))]
pub fn live_checks() -> Vec<Check> {
    vec![Check::new(
        "wifi-direct-live-not-windows",
        "wifi-direct-live",
        "Live Wi-Fi Direct probe",
        Status::NotProbed,
        "Live probe is only available on Windows targets.",
    )
    .detail(format!("Current platform: {}", std::env::consts::OS))
    .detail("Build and run this probe on Windows with --live-probe to collect runtime evidence.")]
}
