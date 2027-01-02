//! Read-only, redacted Web UI endpoint contract for `GET /api/v1/media/now-playing`.
//!
//! This module is the host-testable route model for the Now Playing telemetry
//! summary; it does not bind a listener or log track metadata. The HTTP server
//! layer must add this exact GET path to its closed read-only allowlist and
//! supply [`RequestAuthority`] from the same admin/local-diagnostics request
//! check that guards `/api/v1/diagnostics/*`.
//!
//! Metadata is only returned while `CATPLAY_NOW_PLAYING=1` and the current
//! session has metadata. Otherwise the response is `{"available":false}`.
//! Active responses contain only the bounded text and timing fields from
//! [`NowPlayingSnapshot`]; artwork, identifiers and raw packets are never read
//! or exposed.

use std::fmt;

use catplay_carplay::now_playing::{NowPlayingSnapshot, PlaybackState};
use serde::Serialize;

pub const NOW_PLAYING_PATH: &str = "/api/v1/media/now-playing";
/// Enough for three 256-byte sanitized text fields plus fixed metadata fields.
pub const MAX_NOW_PLAYING_RESPONSE_BYTES: usize = 2048;
pub const SOURCE_IAP2: &str = "iap2";

/// Result of the existing admin/local-diagnostics authorization check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestAuthority {
    Unauthorized,
    Authorized,
}

impl RequestAuthority {
    pub fn from_authorized(authorized: bool) -> Self {
        if authorized { Self::Authorized } else { Self::Unauthorized }
    }
}

/// Request context for the local diagnostics gate used by
/// `/api/v1/diagnostics/*`: explicit opt-in listener, allowed local peer,
/// `Host` equal to the bound local authority, and `Origin` absent or
/// same-origin. An admin request that passed the existing admin token/CSRF
/// check maps directly to [`RequestAuthority::Authorized`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiagnosticsAccess<'a> {
    pub enabled: bool,
    pub local_ip: [u8; 4],
    pub peer_ip: [u8; 4],
    pub host: &'a str,
    pub expected_host: &'a str,
    pub origin: Option<&'a str>,
}

impl DiagnosticsAccess<'_> {
    pub fn authorize(&self) -> RequestAuthority {
        let peer_allowed = if self.local_ip == [127, 0, 0, 1] {
            self.peer_ip == self.local_ip
        } else {
            self.local_ip != [0, 0, 0, 0]
                && self.peer_ip[..3] == self.local_ip[..3]
                && (1..=254).contains(&self.peer_ip[3])
                && self.peer_ip != self.local_ip
        };
        let expected_origin = format!("http://{}", self.expected_host);
        let origin_allowed = match self.origin {
            None => true,
            Some(origin) => origin == expected_origin,
        };
        RequestAuthority::from_authorized(self.enabled && peer_allowed && self.host == self.expected_host && origin_allowed)
    }
}

/// Small Web UI telemetry summary document for Now Playing.
///
/// `available` is true only when the feature is enabled and the current
/// session has metadata. Text is copied from the already sanitized, bounded
/// [`NowPlayingSnapshot`].
#[derive(Clone, PartialEq, Eq)]
pub struct NowPlayingSummary {
    pub available: bool,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u32>,
    pub elapsed_ms: Option<u32>,
    pub playback_status: PlaybackState,
    pub source: &'static str,
}

impl NowPlayingSummary {
    pub fn from_snapshot(enabled: bool, snapshot: &NowPlayingSnapshot) -> Self {
        let available = enabled && *snapshot != NowPlayingSnapshot::default();
        if !available {
            return Self {
                available: false,
                title: None,
                artist: None,
                album: None,
                duration_ms: None,
                elapsed_ms: None,
                playback_status: PlaybackState::Unknown,
                source: SOURCE_IAP2,
            };
        }
        Self {
            available: true,
            title: snapshot.title().map(str::to_owned),
            artist: snapshot.artist().map(str::to_owned),
            album: snapshot.album().map(str::to_owned),
            duration_ms: snapshot.duration_ms(),
            elapsed_ms: snapshot.elapsed_ms(),
            playback_status: snapshot.playback_state(),
            source: SOURCE_IAP2,
        }
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        #[derive(Serialize)]
        struct Unavailable {
            available: bool,
        }

        #[derive(Serialize)]
        struct Available<'a> {
            available: bool,
            title: Option<&'a str>,
            artist: Option<&'a str>,
            album: Option<&'a str>,
            duration_ms: Option<u32>,
            elapsed_ms: Option<u32>,
            playback_status: PlaybackState,
            source: &'a str,
        }

        if !self.available {
            return serde_json::to_string(&Unavailable { available: false });
        }
        serde_json::to_string(&Available {
            available: true,
            title: self.title.as_deref(),
            artist: self.artist.as_deref(),
            album: self.album.as_deref(),
            duration_ms: self.duration_ms,
            elapsed_ms: self.elapsed_ms,
            playback_status: self.playback_status,
            source: self.source,
        })
    }
}

impl fmt::Debug for NowPlayingSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        f.debug_struct("NowPlayingSummary")
            .field("available", &self.available)
            .field("title", &redact(&self.title))
            .field("artist", &redact(&self.artist))
            .field("album", &redact(&self.album))
            .field("duration_ms", &self.duration_ms)
            .field("elapsed_ms", &self.elapsed_ms)
            .field("playback_status", &self.playback_status)
            .field("source", &self.source)
            .finish()
    }
}

/// Pure HTTP response value returned by the endpoint model. `Debug` reports
/// only the status/reason and body length so accidental logging cannot expose
/// track text.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub allow: Option<&'static str>,
    pub body: String,
}

impl fmt::Debug for EndpointResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointResponse")
            .field("status", &self.status)
            .field("reason", &self.reason)
            .field("content_type", &self.content_type)
            .field("allow", &self.allow)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl EndpointResponse {
    fn json(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            allow: None,
            body,
        }
    }

    fn forbidden() -> Self {
        Self::json(403, "Forbidden", r#"{"error":"forbidden"}"#.to_owned())
    }

    fn method_not_allowed() -> Self {
        let mut response = Self::json(405, "Method Not Allowed", r#"{"error":"method_not_allowed"}"#.to_owned());
        response.allow = Some("GET");
        response
    }

    fn unavailable() -> Self {
        Self::json(503, "Service Unavailable", r#"{"error":"unavailable"}"#.to_owned())
    }

    fn summary(summary: &NowPlayingSummary) -> Self {
        let Ok(body) = summary.to_json() else {
            return Self::unavailable();
        };
        if body.len() > MAX_NOW_PLAYING_RESPONSE_BYTES {
            return Self::unavailable();
        }
        Self::json(200, "OK", body)
    }
}

/// Route the pure endpoint model. Returns `None` when `path` is not this
/// endpoint so the caller's router can continue. Authorization is checked
/// before method or metadata, and unauthorized responses never contain track
/// fields.
pub fn route_now_playing(
    method: &str,
    path: &str,
    authority: RequestAuthority,
    enabled: bool,
    snapshot: &NowPlayingSnapshot,
) -> Option<EndpointResponse> {
    if path != NOW_PLAYING_PATH {
        return None;
    }
    if authority != RequestAuthority::Authorized {
        return Some(EndpointResponse::forbidden());
    }
    if method != "GET" {
        return Some(EndpointResponse::method_not_allowed());
    }
    let summary = NowPlayingSummary::from_snapshot(enabled, snapshot);
    Some(EndpointResponse::summary(&summary))
}

/// Live route for the HTTP server layer: reads `CATPLAY_NOW_PLAYING` and the
/// current session snapshot only after authorization and method checks pass.
pub fn route_live_now_playing(method: &str, path: &str, authority: RequestAuthority) -> Option<EndpointResponse> {
    if path != NOW_PLAYING_PATH {
        return None;
    }
    if authority != RequestAuthority::Authorized {
        return Some(EndpointResponse::forbidden());
    }
    if method != "GET" {
        return Some(EndpointResponse::method_not_allowed());
    }
    let summary = now_playing_telemetry_summary();
    Some(EndpointResponse::summary(&summary))
}

/// Live telemetry summary hook for the Web UI. Returns `available: false`
/// unless `CATPLAY_NOW_PLAYING=1` and metadata is known. Never logs track text.
pub fn now_playing_telemetry_summary() -> NowPlayingSummary {
    NowPlayingSummary::from_snapshot(
        crate::now_playing_source::enabled(),
        &crate::now_playing_source::now_playing_snapshot(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, Once};

    use catplay_carplay::now_playing::NowPlayingStore;
    use catplay_csm::msg::{NowPlayingUpdate, NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes, PlaybackStatus};
    use serde_json::Value;

    use super::*;

    static CAPTURED_LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static CAPTURE_LOGGER: CaptureLogger = CaptureLogger;

    struct CaptureLogger;

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                CAPTURED_LOGS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("{} {}", record.level(), record.args()));
            }
        }

        fn flush(&self) {}
    }

    fn capture_logs() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let _ = log::set_logger(&CAPTURE_LOGGER);
            log::set_max_level(log::LevelFilter::Trace);
        });
    }

    fn snapshot(title: &str, artist: &str, album: &str) -> NowPlayingSnapshot {
        let store = NowPlayingStore::new();
        store.apply(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                media_item_artist: Some(artist.into()),
                media_item_album_title: Some(album.into()),
                media_item_playback_duration_in_milliseconds: Some(180_000),
                media_item_artwork_file_transfer_identifier: Some(77),
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                playback_elapsed_time_in_milliseconds: Some(42_000),
                ..Default::default()
            }),
        });
        store.reader().snapshot()
    }

    fn allowed_access() -> DiagnosticsAccess<'static> {
        DiagnosticsAccess {
            enabled: true,
            local_ip: [192, 168, 50, 2],
            peer_ip: [192, 168, 50, 9],
            host: "192.168.50.2:8080",
            expected_host: "192.168.50.2:8080",
            origin: None,
        }
    }

    #[test]
    fn disabled_or_empty_returns_available_false() {
        let active = snapshot("Song", "Artist", "Album");

        let disabled = NowPlayingSummary::from_snapshot(false, &active);
        assert!(!disabled.available);
        assert_eq!(disabled.to_json().unwrap(), r#"{"available":false}"#);
        let response = route_now_playing("GET", NOW_PLAYING_PATH, RequestAuthority::Authorized, false, &active).unwrap();
        assert_eq!((response.status, response.reason), (200, "OK"));
        assert_eq!(response.body, r#"{"available":false}"#);

        let empty = route_now_playing(
            "GET",
            NOW_PLAYING_PATH,
            RequestAuthority::Authorized,
            true,
            &NowPlayingSnapshot::default(),
        )
        .unwrap();
        assert_eq!((empty.status, empty.reason), (200, "OK"));
        assert_eq!(empty.body, r#"{"available":false}"#);
    }

    #[test]
    fn active_metadata_returns_sanitized_fields() {
        let long_album = "A".repeat(300);
        let active = snapshot("  N\u{202E}ight\u{0000}\tDrive  ", "  Band\nName  ", &long_album);
        let response = route_now_playing("GET", NOW_PLAYING_PATH, RequestAuthority::Authorized, true, &active).unwrap();
        assert_eq!((response.status, response.reason), (200, "OK"));
        assert_eq!(response.content_type, "application/json; charset=utf-8");
        assert!(response.body.len() <= MAX_NOW_PLAYING_RESPONSE_BYTES);

        let value: Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(value["available"], true);
        assert_eq!(value["title"], "Night Drive");
        assert_eq!(value["artist"], "Band Name");
        assert_eq!(value["album"].as_str().unwrap().len(), 256);
        assert!(value["album"].as_str().unwrap().chars().all(|c| c == 'A'));
        assert_eq!(value["duration_ms"], 180_000);
        assert_eq!(value["elapsed_ms"], 42_000);
        assert_eq!(value["playback_status"], "playing");
        assert_eq!(value["source"], "iap2");
        assert!(value.get("artwork").is_none());
        assert!(value.get("sampled_at").is_none());
        assert!(!response.body.contains('\u{202E}'));
        assert!(!response.body.contains('\0'));
    }

    #[test]
    fn unauthorized_request_is_rejected_without_metadata() {
        let active = snapshot("Private Title", "Private Artist", "Private Album");
        let denied = route_now_playing("GET", NOW_PLAYING_PATH, RequestAuthority::Unauthorized, true, &active).unwrap();
        assert_eq!((denied.status, denied.reason), (403, "Forbidden"));
        assert_eq!(denied.body, r#"{"error":"forbidden"}"#);
        assert!(!denied.body.contains("Private"));

        // Authorization runs before method dispatch.
        let denied_post = route_now_playing("POST", NOW_PLAYING_PATH, RequestAuthority::Unauthorized, true, &active).unwrap();
        assert_eq!(denied_post.status, 403);

        assert_eq!(allowed_access().authorize(), RequestAuthority::Authorized);
        assert_eq!(
            DiagnosticsAccess {
                enabled: false,
                ..allowed_access()
            }
            .authorize(),
            RequestAuthority::Unauthorized
        );
        assert_eq!(
            DiagnosticsAccess {
                peer_ip: [192, 168, 51, 9],
                ..allowed_access()
            }
            .authorize(),
            RequestAuthority::Unauthorized
        );
        assert_eq!(
            DiagnosticsAccess {
                host: "evil.example",
                ..allowed_access()
            }
            .authorize(),
            RequestAuthority::Unauthorized
        );
        assert_eq!(
            DiagnosticsAccess {
                origin: Some("http://evil.example"),
                ..allowed_access()
            }
            .authorize(),
            RequestAuthority::Unauthorized
        );
        assert_eq!(
            DiagnosticsAccess {
                origin: Some("http://192.168.50.2:8080"),
                ..allowed_access()
            }
            .authorize(),
            RequestAuthority::Authorized
        );
    }

    #[test]
    fn non_get_and_other_paths_follow_http_contract() {
        let active = snapshot("Song", "Artist", "Album");
        let not_allowed = route_now_playing("POST", NOW_PLAYING_PATH, RequestAuthority::Authorized, true, &active).unwrap();
        assert_eq!((not_allowed.status, not_allowed.reason), (405, "Method Not Allowed"));
        assert_eq!(not_allowed.allow, Some("GET"));
        assert_eq!(not_allowed.body, r#"{"error":"method_not_allowed"}"#);

        assert!(route_now_playing("GET", "/api/v1/diagnostics/headunit", RequestAuthority::Authorized, true, &active).is_none());
    }

    #[test]
    fn metadata_is_never_logged() {
        capture_logs();
        CAPTURED_LOGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let secrets = ["SECRET-TITLE-8f2d", "SECRET-ARTIST-8f2d", "SECRET-ALBUM-8f2d"];
        let active = snapshot(secrets[0], secrets[1], secrets[2]);
        let summary = NowPlayingSummary::from_snapshot(true, &active);
        let response = route_now_playing("GET", NOW_PLAYING_PATH, RequestAuthority::Authorized, true, &active).unwrap();
        assert!(response.body.contains(secrets[0]));
        assert!(response.body.contains(secrets[1]));
        assert!(response.body.contains(secrets[2]));

        let debug_summary = format!("{summary:?}");
        let debug_response = format!("{response:?}");
        for secret in secrets {
            assert!(!debug_summary.contains(secret));
            assert!(!debug_response.contains(secret));
        }

        let logs = CAPTURED_LOGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for line in &logs {
            for secret in secrets {
                assert!(!line.contains(secret), "track metadata leaked to log: {line}");
            }
        }
    }
}
