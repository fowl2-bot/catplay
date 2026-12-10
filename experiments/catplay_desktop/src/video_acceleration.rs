//! Offline video acceleration capability detection and fallback selection.
//!
//! This module is intentionally pure/side-effect free: it models what the
//! runtime *may* attempt and what must fail closed. It does not probe GPU
//! devices, create Media Foundation objects, or claim hardware validation.
//! Actual D3D11/MF decode validation requires Windows GPU hardware.
use std::fmt;

/// Backend requested by configuration/env.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendRequest {
    Auto,
    MediaFoundation,
    MediaFoundationD3d11,
    MediaFoundationD3d11Present,
    OpenH264,
}

impl BackendRequest {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "auto" => Ok(Self::Auto),
            "media-foundation" => Ok(Self::MediaFoundation),
            "media-foundation-d3d11" => Ok(Self::MediaFoundationD3d11),
            "media-foundation-d3d11-present" => Ok(Self::MediaFoundationD3d11Present),
            "openh264" => Ok(Self::OpenH264),
            _ => Err(
                "CATPLAY_VIDEO_DECODER must be auto, media-foundation, media-foundation-d3d11, media-foundation-d3d11-present or openh264",
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::MediaFoundation => "media-foundation",
            Self::MediaFoundationD3d11 => "media-foundation-d3d11",
            Self::MediaFoundationD3d11Present => "media-foundation-d3d11-present",
            Self::OpenH264 => "openh264",
        }
    }

    pub fn requires_media_foundation(self) -> bool {
        matches!(
            self,
            Self::MediaFoundation | Self::MediaFoundationD3d11 | Self::MediaFoundationD3d11Present
        )
    }

    pub fn requires_d3d11(self) -> bool {
        matches!(self, Self::MediaFoundationD3d11 | Self::MediaFoundationD3d11Present)
    }

    pub fn direct_present(self) -> bool {
        matches!(self, Self::MediaFoundationD3d11Present)
    }
}

impl fmt::Display for BackendRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fail-closed capability state. Unknown is not Supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityState {
    /// The local precondition is known to be present. This is NOT hardware
    /// validation; runtime probe may still fail.
    Supported,
    /// Known unsupported for this request/platform.
    Unsupported,
    /// Not enough evidence to claim support. Treated as unavailable.
    Unknown,
}

impl CapabilityState {
    pub fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Static/platform capability facts available without touching GPU hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformVideoCapabilities {
    /// Whether the Media Foundation Windows backend is compiled in.
    pub media_foundation_compiled: bool,
    /// Whether D3D11/MF DXGI interop code is compiled in.
    pub d3d11_compiled: bool,
    /// Whether the OpenH264 software backend is compiled in.
    pub openh264_compiled: bool,
}

impl PlatformVideoCapabilities {
    pub const fn current() -> Self {
        Self {
            media_foundation_compiled: cfg!(all(windows, feature = "desktop")),
            d3d11_compiled: cfg!(all(windows, feature = "desktop")),
            openh264_compiled: cfg!(feature = "software-video"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityReport {
    pub request: BackendRequest,
    pub media_foundation: CapabilityState,
    pub d3d11: CapabilityState,
    pub software_fallback: CapabilityState,
    pub reason: &'static str,
}

impl CapabilityReport {
    pub fn fail_closed_blocker(self) -> Option<&'static str> {
        if self.request.requires_media_foundation() && !self.media_foundation.is_supported() {
            return Some(self.reason);
        }
        if self.request.requires_d3d11() && !self.d3d11.is_supported() {
            return Some(self.reason);
        }
        if matches!(self.request, BackendRequest::OpenH264) && !self.software_fallback.is_supported() {
            return Some(self.reason);
        }
        None
    }
}

/// What the runtime should attempt, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendCandidate {
    /// Try Windows Media Foundation H.264. `d3d11`/`direct_present` select
    /// GPU surface path; runtime still must prove the device/MFT works.
    MediaFoundationH264 { d3d11: bool, direct_present: bool },
    /// Try Windows Media Foundation HEVC on D3D11 and run the existing probe.
    /// Only meaningful when HEVC is allowed by settings.
    MediaFoundationHevcD3d11Probe { direct_present: bool },
    /// Software OpenH264 fallback.
    OpenH264Software,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionPlan {
    pub request: BackendRequest,
    pub candidates: &'static [BackendCandidate],
    pub allow_software_fallback: bool,
    pub capability: CapabilityReport,
}

/// Resolve a backend request into an ordered, fail-closed plan.
///
/// The plan only describes candidates to *attempt*. Runtime creation/probe may
/// still fail; callers must surface those failures and only fall back when the
/// plan allows it.
pub fn resolve_backend(
    request: BackendRequest,
    platform: PlatformVideoCapabilities,
    allow_hevc: bool,
) -> SelectionPlan {
    const MF_H264_AUTO: &[BackendCandidate] = &[BackendCandidate::MediaFoundationH264 {
        d3d11: false,
        direct_present: false,
    }];
    const MF_H264_D3D11: &[BackendCandidate] = &[BackendCandidate::MediaFoundationH264 {
        d3d11: true,
        direct_present: false,
    }];
    const MF_H264_D3D11_PRESENT: &[BackendCandidate] = &[BackendCandidate::MediaFoundationH264 {
        d3d11: true,
        direct_present: true,
    }];
    const OPENH264_ONLY: &[BackendCandidate] = &[BackendCandidate::OpenH264Software];
    const AUTO_HEVC_THEN_MF_THEN_SOFT: &[BackendCandidate] = &[
        BackendCandidate::MediaFoundationHevcD3d11Probe { direct_present: false },
        BackendCandidate::MediaFoundationH264 { d3d11: false, direct_present: false },
        BackendCandidate::OpenH264Software,
    ];
    const AUTO_MF_THEN_SOFT: &[BackendCandidate] = &[
        BackendCandidate::MediaFoundationH264 { d3d11: false, direct_present: false },
        BackendCandidate::OpenH264Software,
    ];
    const AUTO_SOFT_ONLY: &[BackendCandidate] = &[BackendCandidate::OpenH264Software];

    let mf = if platform.media_foundation_compiled {
        CapabilityState::Supported
    } else {
        CapabilityState::Unsupported
    };
    let d3d11 = if platform.d3d11_compiled {
        CapabilityState::Supported
    } else {
        CapabilityState::Unsupported
    };
    let software = if platform.openh264_compiled {
        CapabilityState::Supported
    } else {
        CapabilityState::Unsupported
    };

    let mk = |candidates, allow_software_fallback, reason| SelectionPlan {
        request,
        candidates,
        allow_software_fallback,
        capability: CapabilityReport { request, media_foundation: mf, d3d11, software_fallback: software, reason },
    };

    match request {
        BackendRequest::OpenH264 => {
            if software.is_supported() {
                mk(OPENH264_ONLY, false, "software OpenH264 requested")
            } else {
                mk(&[], false, "OpenH264 software decoder is not compiled in")
            }
        }
        BackendRequest::MediaFoundation => {
            if mf.is_supported() {
                mk(MF_H264_AUTO, false, "Media Foundation requested; runtime GPU/device validation still required")
            } else {
                mk(&[], false, "Media Foundation unavailable on this platform")
            }
        }
        BackendRequest::MediaFoundationD3d11 => {
            if !mf.is_supported() {
                mk(&[], false, "Media Foundation unavailable on this platform")
            } else if !d3d11.is_supported() {
                mk(&[], false, "D3D11 acceleration unavailable on this platform")
            } else {
                mk(MF_H264_D3D11, false, "Media Foundation D3D11 requested; runtime GPU/device validation still required")
            }
        }
        BackendRequest::MediaFoundationD3d11Present => {
            if !mf.is_supported() {
                mk(&[], false, "Media Foundation unavailable on this platform")
            } else if !d3d11.is_supported() {
                mk(&[], false, "D3D11 acceleration unavailable on this platform")
            } else {
                mk(MF_H264_D3D11_PRESENT, false, "Media Foundation D3D11 present requested; runtime GPU/device validation still required")
            }
        }
        BackendRequest::Auto => {
            if mf.is_supported() && allow_hevc {
                mk(AUTO_HEVC_THEN_MF_THEN_SOFT, software.is_supported(), "auto: try HEVC D3D11 probe when allowed, then MF H.264, then software fallback")
            } else if mf.is_supported() {
                mk(AUTO_MF_THEN_SOFT, software.is_supported(), "auto: try Media Foundation H.264, then software fallback")
            } else if software.is_supported() {
                mk(AUTO_SOFT_ONLY, false, "auto: Media Foundation unavailable; using software fallback")
            } else {
                mk(&[], false, "auto: no compiled video decoder backend available")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux_like() -> PlatformVideoCapabilities {
        PlatformVideoCapabilities {
            media_foundation_compiled: false,
            d3d11_compiled: false,
            openh264_compiled: true,
        }
    }

    fn windows_like() -> PlatformVideoCapabilities {
        PlatformVideoCapabilities {
            media_foundation_compiled: true,
            d3d11_compiled: true,
            openh264_compiled: true,
        }
    }

    #[test]
    fn parse_request_accepts_known_values_and_rejects_unknown() {
        assert_eq!(BackendRequest::parse("auto").unwrap(), BackendRequest::Auto);
        assert_eq!(BackendRequest::parse("media-foundation").unwrap(), BackendRequest::MediaFoundation);
        assert_eq!(BackendRequest::parse("media-foundation-d3d11").unwrap(), BackendRequest::MediaFoundationD3d11);
        assert_eq!(BackendRequest::parse("media-foundation-d3d11-present").unwrap(), BackendRequest::MediaFoundationD3d11Present);
        assert_eq!(BackendRequest::parse("openh264").unwrap(), BackendRequest::OpenH264);
        assert!(BackendRequest::parse("d3d12").is_err());
        assert!(BackendRequest::parse("").is_err());
    }

    #[test]
    fn explicit_mf_is_fail_closed_when_unavailable() {
        let plan = resolve_backend(BackendRequest::MediaFoundationD3d11Present, linux_like(), false);
        assert!(plan.candidates.is_empty());
        assert!(!plan.allow_software_fallback);
        assert_eq!(plan.capability.media_foundation, CapabilityState::Unsupported);
        assert_eq!(plan.capability.d3d11, CapabilityState::Unsupported);
        assert_eq!(plan.capability.fail_closed_blocker(), Some("Media Foundation unavailable on this platform"));
    }

    #[test]
    fn auto_falls_back_to_software_when_mf_unavailable() {
        let plan = resolve_backend(BackendRequest::Auto, linux_like(), true);
        assert_eq!(plan.candidates, &[BackendCandidate::OpenH264Software]);
        assert!(!plan.allow_software_fallback);
        assert_eq!(plan.capability.fail_closed_blocker(), None);
    }

    #[test]
    fn auto_on_windows_prefers_hevc_probe_then_mf_then_software() {
        let plan = resolve_backend(BackendRequest::Auto, windows_like(), true);
        assert_eq!(plan.candidates, &[
            BackendCandidate::MediaFoundationHevcD3d11Probe { direct_present: false },
            BackendCandidate::MediaFoundationH264 { d3d11: false, direct_present: false },
            BackendCandidate::OpenH264Software,
        ]);
        assert!(plan.allow_software_fallback);
    }

    #[test]
    fn auto_on_windows_without_hevc_skips_probe() {
        let plan = resolve_backend(BackendRequest::Auto, windows_like(), false);
        assert_eq!(plan.candidates, &[
            BackendCandidate::MediaFoundationH264 { d3d11: false, direct_present: false },
            BackendCandidate::OpenH264Software,
        ]);
    }

    #[test]
    fn explicit_openh264_is_fail_closed_when_not_compiled() {
        let caps = PlatformVideoCapabilities { openh264_compiled: false, ..linux_like() };
        let plan = resolve_backend(BackendRequest::OpenH264, caps, false);
        assert!(plan.candidates.is_empty());
        assert_eq!(plan.capability.fail_closed_blocker(), Some("OpenH264 software decoder is not compiled in"));
    }

    #[test]
    fn unknown_capability_state_is_not_supported() {
        assert!(!CapabilityState::Unknown.is_supported());
        assert!(!CapabilityState::Unsupported.is_supported());
        assert!(CapabilityState::Supported.is_supported());
    }

    #[test]
    fn explicit_d3d11_request_does_not_fall_back() {
        let plan = resolve_backend(BackendRequest::MediaFoundationD3d11, windows_like(), false);
        assert_eq!(plan.candidates, &[BackendCandidate::MediaFoundationH264 { d3d11: true, direct_present: false }]);
        assert!(!plan.allow_software_fallback);
        assert_eq!(plan.capability.fail_closed_blocker(), None);
    }

    #[test]
    fn auto_with_no_backends_is_fail_closed() {
        let caps = PlatformVideoCapabilities {
            media_foundation_compiled: false,
            d3d11_compiled: false,
            openh264_compiled: false,
        };
        let plan = resolve_backend(BackendRequest::Auto, caps, true);
        assert!(plan.candidates.is_empty());
        assert_eq!(plan.capability.reason, "auto: no compiled video decoder backend available");
    }
}
