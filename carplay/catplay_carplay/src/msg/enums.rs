use catplay_plist::{plist_bitflags, plist_enum, plist_enum_repr};

plist_bitflags! {
    pub struct DisplayFeature: u8 {
        /// Supports interacting via knobs.
        const KNOBS     = 1 << 1;
        /// Supports interacting via low-fidelity touch.
        const LOWFI_TOUCH     = 1 << 2;
        /// Supports interacting via high-fidelity touch.
        const HIGHFI_TOUCH     = 1 << 3;
        /// Supports interacting via touchpad.
        const TOUCHPAD     = 1 << 4;
    }
}

plist_enum_repr! {
    #[repr(u8)]
    pub enum PrimaryInputDevice {
        /// Legacy head units report zero without a known input type.
        Unknown = 0,
        /// Accessory uses touchscreen as primary input.
        #[default]
        TouchScreen = 1,
        /// Accessory uses touchpad as primary input.
        Touchpad = 2,
        /// Accessory uses knob as primary input.
        Knob = 3,
    }
}

plist_enum! {
    pub enum ExtendedFeature {
        /// Specifies that the accessory supports enhanced Car UI requests (such as AC_BACK handling)
        #[serde(rename = "enhancedRequestCarUI")]
        EnhancedRequestCarUI,
        #[serde(rename = "vocoderInfo")]
        VocoderInfo,
        /// Specifies that the accessory supports accurate audio timestamps
        #[serde(rename = "ProvidesHighAccuracyTimeStamps")]
        HighAccuracyTimeStamps,

        #[serde(other)]
        #[default]
        Invalid,
    }
}

plist_enum! {
    pub enum ControllerFeature {
        UiContext,
        ViewAreas,
        CornerMasks,
        FocusTransfer,
        #[serde(rename = "h.264Level5.1")]
        H264Level51,
        MainBuffered,
        AltScreen,
        EnhancedSiri,
        Hevc,
        SessionManagement,
        LogTransfer,
        #[serde(rename = "iAPChannel")]
        IApChannel,

        VehicleStateProtocol,
        VideoPlayback,

        #[serde(other)]
        #[default]
        Invalid,
    }
}

impl ControllerFeature {
    /// Every real protocol feature in a stable order, excluding the `Invalid` serde catch-all.
    pub const ALL: [ControllerFeature; 14] = [
        ControllerFeature::UiContext,
        ControllerFeature::ViewAreas,
        ControllerFeature::CornerMasks,
        ControllerFeature::FocusTransfer,
        ControllerFeature::H264Level51,
        ControllerFeature::MainBuffered,
        ControllerFeature::AltScreen,
        ControllerFeature::EnhancedSiri,
        ControllerFeature::Hevc,
        ControllerFeature::SessionManagement,
        ControllerFeature::LogTransfer,
        ControllerFeature::IApChannel,
        ControllerFeature::VehicleStateProtocol,
        ControllerFeature::VideoPlayback,
    ];

    /// The per-feature allowlist: controller features CatPlay intentionally proxies between
    /// the car and the iPhone, in the order they are enabled towards the phone.
    ///
    /// A feature may only be added here once a consumer for its proxied messages exists in
    /// CatPlay; keep [`ControllerFeature::is_proxied`] in sync, it is the exhaustive
    /// per-feature decision table enforced by the allowlist tests.
    ///
    /// Do not advertise a feature before its consumer exists:
    /// - view-area transition handling is tracked in #629,
    /// - multi-display support is tracked in #572.
    pub const PROXIED: [ControllerFeature; 2] = [ControllerFeature::AltScreen, ControllerFeature::ViewAreas];

    /// Whether CatPlay intentionally proxies this controller feature between the car and the iPhone.
    ///
    /// This is the exhaustive per-feature decision table backing the [`ControllerFeature::PROXIED`]
    /// allowlist: every variant must be listed explicitly, so adding a feature to the protocol
    /// forces a conscious allow/deny decision here. A feature may only be allowed once a
    /// consumer for its proxied messages exists in CatPlay.
    pub const fn is_proxied(self) -> bool {
        match self {
            // Proxied as-is; consumers exist in catplay_c2a (proxy_rpc/car_manager.rs).
            ControllerFeature::AltScreen | ControllerFeature::ViewAreas => true,

            // No consumer yet: not forwarded, not advertised.
            ControllerFeature::UiContext
            | ControllerFeature::CornerMasks
            | ControllerFeature::FocusTransfer
            | ControllerFeature::H264Level51
            | ControllerFeature::MainBuffered
            | ControllerFeature::EnhancedSiri
            | ControllerFeature::Hevc
            | ControllerFeature::SessionManagement
            | ControllerFeature::LogTransfer
            | ControllerFeature::IApChannel
            | ControllerFeature::VehicleStateProtocol
            | ControllerFeature::VideoPlayback => false,

            // Serde catch-all for unknown features, never proxied.
            ControllerFeature::Invalid => false,
        }
    }
}

/// Returns the controller features to enable towards the phone.
///
/// Features are negotiated as the intersection of the intentional per-feature allowlist
/// ([`ControllerFeature::PROXIED`]), what the phone offers and what the car enabled, in
/// allowlist order. Features without a proxied consumer are never enabled, regardless of
/// what both sides advertise.
pub fn negotiate_proxied_features(offered: &[ControllerFeature], car_enabled: &[ControllerFeature]) -> Vec<ControllerFeature> {
    ControllerFeature::PROXIED
        .into_iter()
        .filter(|feature| offered.contains(feature) && car_enabled.contains(feature))
        .collect()
}

plist_enum! {
    pub enum LimitedUIElement {
        SoftKeyboard,
        SoftPhoneKeypad,
        NonMusicLists,
        MusicLists,
        JapanMaps,

        #[serde(other)]
        #[default]
        Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Subset of the features offered by the iPhone in the logs of issue #40.
    const IPHONE_OFFERED: [ControllerFeature; 5] = [
        ControllerFeature::UiContext,
        ControllerFeature::ViewAreas,
        ControllerFeature::CornerMasks,
        ControllerFeature::H264Level51,
        ControllerFeature::AltScreen,
    ];

    /// The features CatPlay intentionally proxies, listed independently of the allowlist.
    ///
    /// Keep this in sync with `ControllerFeature::PROXIED` and `ControllerFeature::is_proxied`:
    /// a feature may only be added once a consumer for its proxied messages exists (see #629, #572).
    const INTENTIONALLY_PROXIED: [ControllerFeature; 2] = [ControllerFeature::AltScreen, ControllerFeature::ViewAreas];

    #[test]
    fn allowlist_matches_intentionally_proxied_features() {
        let proxied: Vec<ControllerFeature> = ControllerFeature::ALL
            .into_iter()
            .filter(|f| f.is_proxied())
            .collect();

        // Same set of features as the ordered allowlist; the exhaustive decision table and
        // `PROXIED` must never drift apart.
        assert_eq!(proxied.len(), INTENTIONALLY_PROXIED.len());
        for feature in INTENTIONALLY_PROXIED {
            assert!(
                proxied.contains(&feature),
                "{feature:?} is intentionally proxied but not allowed by is_proxied"
            );
        }
        for feature in proxied {
            assert!(
                INTENTIONALLY_PROXIED.contains(&feature),
                "{feature:?} is allowed by is_proxied but has no consumer"
            );
        }
    }

    #[test]
    fn negotiation_enables_features_offered_by_iphone_and_enabled_by_car() {
        let car_enabled = [ControllerFeature::ViewAreas, ControllerFeature::AltScreen];

        assert_eq!(
            negotiate_proxied_features(&IPHONE_OFFERED, &car_enabled),
            vec![ControllerFeature::AltScreen, ControllerFeature::ViewAreas]
        );
    }

    #[test]
    fn negotiation_does_not_enable_alt_screen_if_car_did_not_enable_it() {
        let car_enabled = [ControllerFeature::ViewAreas];

        assert_eq!(
            negotiate_proxied_features(&IPHONE_OFFERED, &car_enabled),
            vec![ControllerFeature::ViewAreas]
        );
    }

    #[test]
    fn negotiation_does_not_enable_alt_screen_if_iphone_did_not_offer_it() {
        let offered = [ControllerFeature::UiContext, ControllerFeature::ViewAreas];
        let car_enabled = [ControllerFeature::ViewAreas, ControllerFeature::AltScreen];

        assert_eq!(
            negotiate_proxied_features(&offered, &car_enabled),
            vec![ControllerFeature::ViewAreas]
        );
    }

    #[test]
    fn negotiation_never_enables_features_that_are_not_proxied() {
        // Both sides support these features, but CatPlay cannot proxy them as-is.
        let both = [ControllerFeature::UiContext, ControllerFeature::H264Level51];

        assert!(negotiate_proxied_features(&both, &both).is_empty());
    }

    #[test]
    fn negotiation_enables_nothing_without_car_features() {
        assert!(negotiate_proxied_features(&IPHONE_OFFERED, &[]).is_empty());
    }

    /// Matrix test: the phone offers every protocol feature, the car enables every subset of
    /// them, and the negotiated result is exactly the intersection of the intentionally
    /// proxied features with what both sides support, in allowlist order.
    #[test]
    fn negotiation_matrix_is_intersection_of_intentionally_proxied_features() {
        assert_eq!(ControllerFeature::PROXIED.as_slice(), INTENTIONALLY_PROXIED);

        let offered = ControllerFeature::ALL;

        for mask in 0u32..(1 << ControllerFeature::ALL.len()) {
            let car_enabled: Vec<ControllerFeature> = ControllerFeature::ALL
                .into_iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, feature)| feature)
                .collect();

            let expected: Vec<ControllerFeature> = INTENTIONALLY_PROXIED
                .into_iter()
                .filter(|feature| offered.contains(feature) && car_enabled.contains(feature))
                .collect();

            assert_eq!(
                negotiate_proxied_features(&offered, &car_enabled),
                expected,
                "mismatch for car_enabled subset mask {mask:#x} ({car_enabled:?})"
            );
        }
    }
}
