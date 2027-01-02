use catplay_plist::{FlexU64, Input, codec::Error, plist_bitflags, plist_enum, plist_enum_repr};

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
        #[plist(rename = "enhancedRequestCarUI")]
        EnhancedRequestCarUI,
        #[plist(rename = "vocoderInfo")]
        VocoderInfo,
        /// Specifies that the accessory supports accurate audio timestamps
        #[plist(rename = "ProvidesHighAccuracyTimeStamps")]
        HighAccuracyTimeStamps,

        #[plist(other)]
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
        #[plist(rename = "h.264Level5.1")]
        H264Level51,
        MainBuffered,
        AltScreen,
        EnhancedSiri,
        Hevc,
        SessionManagement,
        LogTransfer,
        #[plist(rename = "iAPChannel")]
        IApChannel,

        VehicleStateProtocol,
        VideoPlayback,

        #[plist(other)]
        #[default]
        Invalid,
    }
}

/// Single opt-in switch for experimental controller-feature passthrough.
///
/// Default off. Only `1` or `true` arms it; every other value (including
/// unset) keeps the default `[AltScreen, ViewAreas]` allowlist unchanged.
pub const EXPERIMENTAL_FEATURES_ENV: &str = "CATPLAY_EXPERIMENTAL_FEATURES";

/// Per-feature proxy decision, exhaustive over [`ControllerFeature`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureProxyDecision {
    /// Proxied whenever both the phone offers it and the car enabled it.
    Proxied,
    /// Proxied only when [`EXPERIMENTAL_FEATURES_ENV`] is armed AND the car's
    /// `/info` satisfies the feature's structure requirements.
    Experimental,
    /// Not proxied: CatPlay lacks the protocol consumer or structure relay.
    Deferred,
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

    /// The default per-feature allowlist: controller features CatPlay proxies between the
    /// car and the iPhone with no opt-in, in the order they are enabled towards the phone.
    ///
    /// A feature may only be added here once a consumer for its proxied messages exists in
    /// CatPlay; keep [`ControllerFeature::is_proxied`] in sync, it is the exhaustive
    /// per-feature decision table enforced by the allowlist tests.
    ///
    /// Do not advertise a feature before its consumer exists:
    /// - view-area transition handling is tracked in #629,
    /// - multi-display support is tracked in #572.
    pub const PROXIED: [ControllerFeature; 2] = [ControllerFeature::AltScreen, ControllerFeature::ViewAreas];

    /// Features enabled only behind [`EXPERIMENTAL_FEATURES_ENV`] (`CATPLAY_EXPERIMENTAL_FEATURES=1`).
    ///
    /// Audit (default off avoids expanding the test matrix):
    /// - `H264Level51`: capability token only; no new stream/command or `/info`
    ///   structure. The existing screen proxy re-wraps arbitrary H.264 NALs.
    /// - `Hevc`: screen proxy already decodes hvcC/Annex-B, marks keyframes and
    ///   re-serializes hvcC; the Toggle is still gated on the car's `/info`
    ///   carrying `hevcInfo`, and that key is forwarded only while `Hevc` is
    ///   actually enabled.
    /// - `CornerMasks`: `/info` display `cornerMasks` is already relayed. The
    ///   phone's optional `topLeftCornerMask` is ignored by CatPlay's screen
    ///   SETUP and absent on the car's SETUP is explicitly legal (full-bleed).
    ///   Eligible only when the car's `/info` declares `cornerMasks` on at least
    ///   one display without a mutually-exclusive `safeArea`.
    /// - `VideoPlayback`: requires the car's `/info videoPlaybackInfo`
    ///   (relayed as an opaque plist value preserving unknown keys). RTSP
    ///   stream type 130 SETUP/TEARDOWN and playback `/command` messages are
    ///   proxied pass-through on the media/control path while negotiated.
    ///
    /// Explicitly deferred (not here) because CatPlay lacks the required wire
    /// consumers and advertising them would fail session activation or stall:
    /// - `MainBuffered`: needs `/info mainBufferedInfo`, stream type 103, APAP
    ///   framing and GETANCHOR/SETRATE/FLUSH BUFFERED methods.
    /// - `FocusTransfer`: needs `viewAreaSupportsFocusTransfer` structures that
    ///   the display/view-area relay drops.
    /// - `VehicleStateProtocol`: needs `/info vehicleStateProtocolInfo` and the
    ///   vehicle-data channel.
    /// - `UiContext`, `EnhancedSiri`, `SessionManagement`, `LogTransfer`,
    ///   `IApChannel`: each needs `/info` structures and/or commands/channels
    ///   not modeled by the proxy.
    pub const EXPERIMENTAL_PROXIED: [ControllerFeature; 4] = [
        ControllerFeature::H264Level51,
        ControllerFeature::Hevc,
        ControllerFeature::CornerMasks,
        ControllerFeature::VideoPlayback,
    ];

    /// All protocol features intentionally not forwarded yet, kept explicit so
    /// adding a protocol variant forces a conscious decision.
    pub const DEFERRED_FEATURES: [ControllerFeature; 8] = [
        ControllerFeature::UiContext,
        ControllerFeature::FocusTransfer,
        ControllerFeature::MainBuffered,
        ControllerFeature::EnhancedSiri,
        ControllerFeature::SessionManagement,
        ControllerFeature::LogTransfer,
        ControllerFeature::IApChannel,
        ControllerFeature::VehicleStateProtocol,
    ];

    /// Exhaustive per-feature decision table.
    ///
    /// Every variant must be listed explicitly so adding a protocol feature
    /// forces an allow/experimental/defer decision here.
    pub const fn proxy_decision(self) -> FeatureProxyDecision {
        match self {
            // Proxied as-is; consumers exist in catplay_c2a (proxy_rpc/car_manager.rs).
            ControllerFeature::AltScreen | ControllerFeature::ViewAreas => FeatureProxyDecision::Proxied,

            // Verified passthrough behind the single experimental opt-in.
            ControllerFeature::H264Level51
            | ControllerFeature::Hevc
            | ControllerFeature::CornerMasks
            | ControllerFeature::VideoPlayback => FeatureProxyDecision::Experimental,

            // No consumer/structure relay yet: not forwarded, not advertised.
            ControllerFeature::UiContext
            | ControllerFeature::FocusTransfer
            | ControllerFeature::MainBuffered
            | ControllerFeature::EnhancedSiri
            | ControllerFeature::SessionManagement
            | ControllerFeature::LogTransfer
            | ControllerFeature::IApChannel
            | ControllerFeature::VehicleStateProtocol => FeatureProxyDecision::Deferred,

            // Serde catch-all for unknown features, never proxied.
            ControllerFeature::Invalid => FeatureProxyDecision::Deferred,
        }
    }

    /// Whether CatPlay intentionally proxies this controller feature between the car and the iPhone
    /// without any experimental opt-in.
    pub const fn is_proxied(self) -> bool {
        matches!(self.proxy_decision(), FeatureProxyDecision::Proxied)
    }

    /// Whether this feature is verified safe to proxy behind [`EXPERIMENTAL_FEATURES_ENV`].
    pub const fn is_experimental_proxied(self) -> bool {
        matches!(self.proxy_decision(), FeatureProxyDecision::Experimental)
    }

    /// Whether this feature is intentionally deferred (unverified or unsupported proxy path).
    pub const fn is_deferred(self) -> bool {
        matches!(self.proxy_decision(), FeatureProxyDecision::Deferred)
    }
}

/// Pure parser for the experimental opt-in value.
pub fn experimental_features_enabled_in(value: Option<&str>) -> bool {
    matches!(value, Some("1") | Some("true"))
}

/// Reads [`EXPERIMENTAL_FEATURES_ENV`]; default off.
pub fn experimental_features_enabled() -> bool {
    experimental_features_enabled_in(std::env::var(EXPERIMENTAL_FEATURES_ENV).ok().as_deref())
}

/// Controller features CatPlay offers to the car during initial SETUP.
///
/// The car's response is still intersected with the phone offer and this list
/// by the proxy; experimental features are offered only when opted in so a car
/// that advertises them is observable without changing default-off behavior.
pub fn offered_controller_features(experimental: bool) -> Vec<ControllerFeature> {
    let mut features = ControllerFeature::PROXIED.to_vec();
    if experimental {
        features.extend(ControllerFeature::EXPERIMENTAL_PROXIED);
    }
    features
}

/// Returns the controller features to enable towards the phone with default (opt-in off) policy.
pub fn negotiate_proxied_features(offered: &[ControllerFeature], car_enabled: &[ControllerFeature]) -> Vec<ControllerFeature> {
    negotiate_proxied_features_with(offered, car_enabled, false)
}

/// Returns the controller features to enable towards the phone.
///
/// Features are negotiated as the intersection of CatPlay's per-feature
/// allowlist (default [`ControllerFeature::PROXIED`], plus
/// [`ControllerFeature::EXPERIMENTAL_PROXIED`] only when `experimental` is
/// true), what the phone offers and what the car enabled, in allowlist order.
/// Features without a proxied consumer are never enabled, regardless of what
/// both sides advertise.
pub fn negotiate_proxied_features_with(
    offered: &[ControllerFeature],
    car_enabled: &[ControllerFeature],
    experimental: bool,
) -> Vec<ControllerFeature> {
    let mut enabled: Vec<ControllerFeature> = ControllerFeature::PROXIED
        .into_iter()
        .filter(|feature| offered.contains(feature) && car_enabled.contains(feature))
        .collect();
    if experimental {
        enabled.extend(
            ControllerFeature::EXPERIMENTAL_PROXIED
                .into_iter()
                .filter(|feature| offered.contains(feature) && car_enabled.contains(feature)),
        );
    }
    enabled
}

plist_enum! {
    pub enum LimitedUIElement {
        SoftKeyboard,
        SoftPhoneKeypad,
        NonMusicLists,
        MusicLists,
        JapanMaps,

        #[plist(other)]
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

    const EXPERIMENTAL_ALLOWED: [ControllerFeature; 4] = [
        ControllerFeature::H264Level51,
        ControllerFeature::Hevc,
        ControllerFeature::CornerMasks,
        ControllerFeature::VideoPlayback,
    ];

    #[test]
    fn decision_table_partitions_every_protocol_feature() {
        let mut classified = Vec::new();
        classified.extend(ControllerFeature::PROXIED);
        classified.extend(ControllerFeature::EXPERIMENTAL_PROXIED);
        classified.extend(ControllerFeature::DEFERRED_FEATURES);
        assert_eq!(classified.len(), ControllerFeature::ALL.len());
        for feature in ControllerFeature::ALL {
            assert_eq!(
                classified.iter().filter(|f| **f == feature).count(),
                1,
                "{feature:?} must appear exactly once in the decision table"
            );
        }
        for feature in ControllerFeature::PROXIED {
            assert_eq!(feature.proxy_decision(), FeatureProxyDecision::Proxied);
            assert!(feature.is_proxied());
            assert!(!feature.is_experimental_proxied());
            assert!(!feature.is_deferred());
        }
        for feature in EXPERIMENTAL_ALLOWED {
            assert_eq!(feature.proxy_decision(), FeatureProxyDecision::Experimental);
            assert!(feature.is_experimental_proxied());
            assert!(!feature.is_proxied());
            assert!(!feature.is_deferred());
        }
        for feature in ControllerFeature::DEFERRED_FEATURES {
            assert_eq!(feature.proxy_decision(), FeatureProxyDecision::Deferred);
            assert!(feature.is_deferred());
            assert!(!feature.is_proxied());
            assert!(!feature.is_experimental_proxied());
        }
        assert_eq!(ControllerFeature::EXPERIMENTAL_PROXIED, EXPERIMENTAL_ALLOWED);
        assert!(ControllerFeature::Invalid.is_deferred());
    }

    #[test]
    fn experimental_env_is_single_opt_in_default_off() {
        for value in [None, Some(""), Some("0"), Some("false"), Some("TRUE"), Some("yes"), Some("2")] {
            assert!(!experimental_features_enabled_in(value), "{value:?} must not arm experimental features");
        }
        for value in [Some("1"), Some("true")] {
            assert!(experimental_features_enabled_in(value), "{value:?} must arm experimental features");
        }
        assert_eq!(offered_controller_features(false), ControllerFeature::PROXIED.to_vec());
        assert_eq!(
            offered_controller_features(true),
            [
                ControllerFeature::AltScreen,
                ControllerFeature::ViewAreas,
                ControllerFeature::H264Level51,
                ControllerFeature::Hevc,
                ControllerFeature::CornerMasks,
                ControllerFeature::VideoPlayback,
            ]
            .to_vec()
        );
    }

    #[test]
    fn opt_in_enables_only_verified_safe_features_when_both_sides_advertise() {
        let both = ControllerFeature::ALL;

        assert_eq!(
            negotiate_proxied_features_with(&both, &both, false),
            vec![ControllerFeature::AltScreen, ControllerFeature::ViewAreas]
        );
        assert_eq!(
            negotiate_proxied_features_with(&both, &both, true),
            vec![
                ControllerFeature::AltScreen,
                ControllerFeature::ViewAreas,
                ControllerFeature::H264Level51,
                ControllerFeature::Hevc,
                ControllerFeature::CornerMasks,
                ControllerFeature::VideoPlayback,
            ]
        );

        // Even with opt-in, a feature needs both the phone offer and the car enable.
        assert!(negotiate_proxied_features_with(&EXPERIMENTAL_ALLOWED, &[], true).is_empty());
        assert!(negotiate_proxied_features_with(&[], &EXPERIMENTAL_ALLOWED, true).is_empty());

        let offered = [ControllerFeature::Hevc, ControllerFeature::CornerMasks];
        let car_enabled = [ControllerFeature::CornerMasks, ControllerFeature::H264Level51];
        assert_eq!(
            negotiate_proxied_features_with(&offered, &car_enabled, true),
            vec![ControllerFeature::CornerMasks]
        );
    }

    #[test]
    fn opt_in_never_enables_deferred_or_unknown_features() {
        let deferred = ControllerFeature::DEFERRED_FEATURES;
        assert_eq!(
            negotiate_proxied_features_with(&deferred, &deferred, true),
            Vec::<ControllerFeature>::new()
        );
        assert_eq!(
            negotiate_proxied_features_with(&[ControllerFeature::Invalid], &[ControllerFeature::Invalid], true),
            Vec::<ControllerFeature>::new()
        );
        // MainBuffered remains deferred: it requires /info mainBufferedInfo,
        // stream type 103, APAP framing and extra RTSP rate/flush methods.
        assert!(!ControllerFeature::MainBuffered.is_proxied());
        assert!(!ControllerFeature::MainBuffered.is_experimental_proxied());
        assert!(ControllerFeature::MainBuffered.is_deferred());
        // VideoPlayback is opt-in only, never in the default-off allowlist.
        assert!(!ControllerFeature::VideoPlayback.is_proxied());
        assert!(ControllerFeature::VideoPlayback.is_experimental_proxied());
        assert!(!ControllerFeature::VideoPlayback.is_deferred());
    }

    #[test]
    fn experimental_feature_requires_matching_car_info_structures() {
        use crate::msg::{Display, HevcInfo, InfoMessageResponse, SafeArea, ViewArea};

        let mut info = InfoMessageResponse::default();
        assert!(info.supports_experimental_feature(ControllerFeature::H264Level51));
        assert!(!info.supports_experimental_feature(ControllerFeature::Hevc));
        assert!(!info.supports_experimental_feature(ControllerFeature::CornerMasks));
        assert!(!info.supports_experimental_feature(ControllerFeature::VideoPlayback));

        info.hevc_info = Some(HevcInfo::default());
        assert!(info.supports_experimental_feature(ControllerFeature::Hevc));
        info.video_playback_info = Some(catplay_plist::Value::Dictionary(catplay_plist::Dictionary::new()));
        assert!(info.supports_experimental_feature(ControllerFeature::VideoPlayback));

        let mut display = Display {
            corner_masks: Some(true.into()),
            ..Default::default()
        };
        info.displays = vec![display.clone()];
        assert!(info.supports_experimental_feature(ControllerFeature::CornerMasks));

        display.view_areas = Some(vec![ViewArea {
            origin_x_pixels: 0,
            origin_y_pixels: 0,
            width_pixels: 800,
            height_pixels: 480,
            safe_area: Some(SafeArea {
                origin_x_pixels: 0,
                origin_y_pixels: 0,
                width_pixels: 800,
                height_pixels: 480,
            }),
            view_area_status_bar_edge: None,
            view_area_transition_control: None,
        }]);
        info.displays.push(display.clone());
        assert!(
            !info.supports_experimental_feature(ControllerFeature::CornerMasks),
            "a valid masked display must not hide a conflicting one"
        );
        info.displays = vec![display];
        assert!(
            !info.supports_experimental_feature(ControllerFeature::CornerMasks),
            "cornerMasks plus safeArea is a hard iPhone validator failure"
        );
    }
}

pub(crate) fn decode_display_feature(input: Input<'_>) -> Result<DisplayFeature, Error> {
    let bits = input.decode::<u8>()?;
    let unknown = bits & !DisplayFeature::all().bits();
    if unknown != 0 {
        crate::unknown_protocol::record_bits("airplay", "display_feature_bit", u128::from(unknown));
    }
    Ok(DisplayFeature::from_bits_truncate(bits))
}

pub(crate) fn decode_primary_input_device(input: Input<'_>) -> Result<PrimaryInputDevice, Error> {
    let value = *input.decode::<FlexU64>()?;
    Ok(match value {
        0 => PrimaryInputDevice::Unknown,
        1 => PrimaryInputDevice::TouchScreen,
        2 => PrimaryInputDevice::Touchpad,
        3 => PrimaryInputDevice::Knob,
        other => {
            crate::unknown_protocol::record_id("airplay", "primary_input_device", other);
            PrimaryInputDevice::Unknown
        }
    })
}

pub(crate) fn decode_optional_primary_input_device(input: Input<'_>) -> Result<Option<PrimaryInputDevice>, Error> {
    decode_primary_input_device(input).map(Some)
}
