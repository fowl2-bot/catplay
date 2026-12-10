use catplay_carplay::{msg::ControllerFeature, msg::InfoMessageResponse};
use log::warn;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CodecLimit {
    #[default]
    Auto,
    AvcOnly,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HeadUnitVideoProfiles {
    /// Explicit local selection by profile id. This resolves ambiguity and is session-frozen.
    pub selected: Option<String>,
    pub profiles: Vec<HeadUnitVideoProfile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HeadUnitVideoProfile {
    pub id: String,
    pub manufacturer: String,
    pub model: String,
    pub hardware_revision: Option<String>,
    pub firmware_revision: Option<String>,
    pub source_version: Option<String>,
    pub codec_limit: CodecLimit,
}

impl Default for HeadUnitVideoProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            manufacturer: String::new(),
            model: String::new(),
            hardware_revision: None,
            firmware_revision: None,
            source_version: None,
            codec_limit: CodecLimit::Auto,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedHeadUnitVideoProfile {
    pub id: Option<String>,
    pub codec_limit: CodecLimit,
}

impl HeadUnitVideoProfiles {
    pub fn resolve(&self, info: &InfoMessageResponse) -> ResolvedHeadUnitVideoProfile {
        if let Some(selected) = self.selected.as_deref() {
            if let Some(profile) = self.profiles.iter().find(|p| p.id == selected) {
                return resolved(profile);
            }
            warn!(
                "head-unit video profile {selected:?} was explicitly selected but is not configured; restricting video to AVC"
            );
            return ResolvedHeadUnitVideoProfile {
                id: None,
                codec_limit: CodecLimit::AvcOnly,
            };
        }
        if info.manufacturer.trim().is_empty() || info.model.trim().is_empty() {
            return ResolvedHeadUnitVideoProfile::default();
        }
        let mut matches = self.profiles.iter().filter(|p| {
            !p.manufacturer.trim().is_empty()
                && !p.model.trim().is_empty()
                && eq(&p.manufacturer, &info.manufacturer)
                && eq(&p.model, &info.model)
                && optional_eq(&p.hardware_revision, &info.hardware_revision)
                && optional_eq(&p.firmware_revision, &info.firmware_revision)
                && optional_eq(&p.source_version, &info.source_version)
        });
        let Some(profile) = matches.next() else {
            return ResolvedHeadUnitVideoProfile::default();
        };
        if matches.next().is_some() {
            return ResolvedHeadUnitVideoProfile::default();
        }
        resolved(profile)
    }
}

fn resolved(profile: &HeadUnitVideoProfile) -> ResolvedHeadUnitVideoProfile {
    ResolvedHeadUnitVideoProfile {
        id: Some(profile.id.clone()),
        codec_limit: profile.codec_limit,
    }
}
fn eq(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}
fn optional_eq(selector: &Option<String>, actual: &str) -> bool {
    selector.as_deref().is_none_or(|value| eq(value, actual))
}

impl ResolvedHeadUnitVideoProfile {
    /// Profiles only narrow the existing negotiated feature intersection.
    pub fn restrict_features(&self, features: &mut Vec<ControllerFeature>) {
        if self.codec_limit == CodecLimit::AvcOnly {
            features.retain(|feature| *feature != ControllerFeature::Hevc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> InfoMessageResponse {
        InfoMessageResponse {
            manufacturer: "Acme".into(),
            model: "Model X".into(),
            firmware_revision: "2.1".into(),
            ..Default::default()
        }
    }
    fn avc_profile() -> HeadUnitVideoProfile {
        HeadUnitVideoProfile {
            id: "acme-x-v2".into(),
            manufacturer: "Acme".into(),
            model: "Model X".into(),
            firmware_revision: Some("2.1".into()),
            codec_limit: CodecLimit::AvcOnly,
            ..Default::default()
        }
    }

    #[test]
    fn exact_profile_match_and_unknown_default() {
        let profiles = HeadUnitVideoProfiles {
            profiles: vec![avc_profile()],
            ..Default::default()
        };
        assert_eq!(profiles.resolve(&info()).codec_limit, CodecLimit::AvcOnly);
        let unknown = InfoMessageResponse::default();
        assert_eq!(profiles.resolve(&unknown), ResolvedHeadUnitVideoProfile::default());
    }

    #[test]
    fn ambiguous_match_uses_default_and_explicit_selection_resolves_it() {
        let profiles = HeadUnitVideoProfiles {
            profiles: vec![avc_profile(), avc_profile()],
            ..Default::default()
        };
        assert_eq!(profiles.resolve(&info()), ResolvedHeadUnitVideoProfile::default());
        let selected = HeadUnitVideoProfiles {
            selected: Some("acme-x-v2".into()),
            ..profiles
        };
        assert_eq!(
            selected
                .resolve(&InfoMessageResponse::default())
                .codec_limit,
            CodecLimit::AvcOnly
        );
    }

    #[test]
    fn unmatched_head_unit_without_selection_defaults_to_auto() {
        let profiles = HeadUnitVideoProfiles {
            profiles: vec![avc_profile()],
            ..Default::default()
        };
        assert_eq!(
            profiles
                .resolve(&InfoMessageResponse::default())
                .codec_limit,
            CodecLimit::Auto,
            "without an explicit selection an unmatched head unit keeps the automatic default"
        );
        assert_eq!(
            profiles.resolve(&info()).codec_limit,
            CodecLimit::AvcOnly,
            "a unique automatic match still applies the profile"
        );
    }

    #[test]
    fn missing_explicit_selection_fails_closed_to_avc() {
        let profiles = HeadUnitVideoProfiles {
            selected: Some("missing-profile".into()),
            profiles: vec![avc_profile()],
        };
        let resolved = profiles.resolve(&info());
        assert_eq!(
            resolved,
            ResolvedHeadUnitVideoProfile {
                id: None,
                codec_limit: CodecLimit::AvcOnly,
            },
            "a missing explicitly selected profile must disable HEVC instead of falling back to Auto"
        );
        let mut features = vec![ControllerFeature::AltScreen, ControllerFeature::Hevc];
        resolved.restrict_features(&mut features);
        assert_eq!(features, vec![ControllerFeature::AltScreen]);
    }

    #[test]
    fn explicit_selection_preserves_the_selected_profile_limit() {
        let auto = HeadUnitVideoProfile {
            id: "acme-x-auto".into(),
            codec_limit: CodecLimit::Auto,
            ..avc_profile()
        };
        let avc = HeadUnitVideoProfile {
            id: "acme-x-avc".into(),
            codec_limit: CodecLimit::AvcOnly,
            ..avc_profile()
        };
        let mut profiles = HeadUnitVideoProfiles {
            profiles: vec![auto, avc],
            ..Default::default()
        };
        profiles.selected = Some("acme-x-auto".into());
        assert_eq!(profiles.resolve(&info()).codec_limit, CodecLimit::Auto);
        profiles.selected = Some("acme-x-avc".into());
        assert_eq!(profiles.resolve(&info()).codec_limit, CodecLimit::AvcOnly);
    }

    #[test]
    fn codec_profile_only_restricts_and_auto_preserves_intersection() {
        let offered = vec![ControllerFeature::AltScreen, ControllerFeature::Hevc];
        let mut avc = offered.clone();
        ResolvedHeadUnitVideoProfile {
            id: None,
            codec_limit: CodecLimit::AvcOnly,
        }
        .restrict_features(&mut avc);
        assert_eq!(avc, vec![ControllerFeature::AltScreen]);
        let mut auto = offered.clone();
        ResolvedHeadUnitVideoProfile::default().restrict_features(&mut auto);
        assert_eq!(auto, offered);
    }
}
