//! Bounded, text-only Now Playing metadata taken from iAP2 `NowPlayingUpdate`.
//!
//! One [`NowPlayingStore`] is owned by whoever reads the phone's iAP2 session.
//! It hands out cloneable [`NowPlayingReader`]s for display and export. Album
//! art, identifiers, queue and app details are never copied. Text is sanitized
//! on the way in, and `Debug` does not print it.
//!
//! The producer must call [`NowPlayingStore::clear`] when the phone disconnects.
//! The phone sends nothing while playback is paused, so the producer also calls
//! [`NowPlayingStore::confirm_alive`] while its session is up. Without either an
//! update or a confirmation for [`STALE_AFTER`], the data is discarded.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use catplay_csm::msg::{NowPlayingUpdate, PlaybackStatus};
use serde::Serialize;

use crate::fingerprint::Fingerprint;

pub const SCHEMA_VERSION: u8 = 1;
/// Upper bound of each text field, in UTF-8 bytes.
pub const MAX_TEXT_BYTES: usize = 256;
/// Upper bound of [`NowPlayingSnapshot::to_json`] output, in bytes.
pub const MAX_JSON_BYTES: usize = 2048;
pub const STALE_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackState {
    Playing,
    Paused,
    Stopped,
    #[default]
    Unknown,
}

impl From<PlaybackStatus> for PlaybackState {
    fn from(status: PlaybackStatus) -> Self {
        match status {
            PlaybackStatus::Playing | PlaybackStatus::SeekForward | PlaybackStatus::SeekBackward => Self::Playing,
            PlaybackStatus::Paused => Self::Paused,
            PlaybackStatus::Stopped => Self::Stopped,
        }
    }
}

/// Immutable copy of the current metadata. The default value means "nothing known".
#[derive(Clone, Default, PartialEq, Eq)]
pub struct NowPlayingSnapshot {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    playback_state: PlaybackState,
    duration_ms: Option<u32>,
    elapsed_ms: Option<u32>,
    sampled_at: Option<u64>,
}

impl NowPlayingSnapshot {
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn artist(&self) -> Option<&str> {
        self.artist.as_deref()
    }

    pub fn album(&self) -> Option<&str> {
        self.album.as_deref()
    }

    pub fn playback_state(&self) -> PlaybackState {
        self.playback_state
    }

    /// `None` when unknown, including live streams (the phone reports 0).
    pub fn duration_ms(&self) -> Option<u32> {
        self.duration_ms
    }

    /// Position at [`Self::sampled_at`]; it is not advanced on read.
    pub fn elapsed_ms(&self) -> Option<u32> {
        self.elapsed_ms
    }

    /// Unix time in milliseconds at which `elapsed_ms` was last observed.
    pub fn sampled_at(&self) -> Option<u64> {
        self.sampled_at
    }

    /// Lightweight change fingerprint covering metadata, playback status and a
    /// one-second progress bucket. Allocates nothing and includes no raw bytes.
    pub fn fingerprint(&self) -> u64 {
        let mut fp = Fingerprint::new();
        fp.opt_str(self.title());
        fp.opt_str(self.artist());
        fp.opt_str(self.album());
        fp.u8(match self.playback_state {
            PlaybackState::Playing => 0,
            PlaybackState::Paused => 1,
            PlaybackState::Stopped => 2,
            PlaybackState::Unknown => 3,
        });
        let elapsed = match (self.elapsed_ms, self.duration_ms) {
            (Some(elapsed), Some(duration)) => Some(elapsed.min(duration)),
            (elapsed, _) => elapsed,
        };
        fp.option(self.duration_ms, |fp, value| fp.u32(value));
        fp.option(elapsed.map(|value| value / 1000), |fp, value| fp.u32(value));
        fp.finish()
    }

    /// The `schema_version: 1` document. Unknown values are explicit `null`s.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        #[derive(Serialize)]
        struct DocumentV1<'a> {
            schema_version: u8,
            title: Option<&'a str>,
            artist: Option<&'a str>,
            album: Option<&'a str>,
            playback_state: PlaybackState,
            duration_ms: Option<u32>,
            elapsed_ms: Option<u32>,
            sampled_at: Option<u64>,
        }
        serde_json::to_string(&DocumentV1 {
            schema_version: SCHEMA_VERSION,
            title: self.title(),
            artist: self.artist(),
            album: self.album(),
            playback_state: self.playback_state,
            duration_ms: self.duration_ms,
            elapsed_ms: self.elapsed_ms,
            sampled_at: self.sampled_at,
        })
    }
}

impl fmt::Debug for NowPlayingSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        f.debug_struct("NowPlayingSnapshot")
            .field("title", &redact(&self.title))
            .field("artist", &redact(&self.artist))
            .field("album", &redact(&self.album))
            .field("playback_state", &self.playback_state)
            .field("duration_ms", &self.duration_ms)
            .field("elapsed_ms", &self.elapsed_ms)
            .field("sampled_at", &self.sampled_at)
            .finish()
    }
}

#[derive(Default)]
struct State {
    snapshot: NowPlayingSnapshot,
    /// Last update or liveness confirmation; `None` while nothing is held.
    alive_at: Option<Instant>,
}

impl State {
    fn expire(&mut self, now: Instant) {
        if self
            .alive_at
            .is_some_and(|at| now.saturating_duration_since(at) > STALE_AFTER)
        {
            *self = Self::default();
        }
    }

    fn apply(&mut self, update: &NowPlayingUpdate, now: Instant, unix_ms: u64) {
        self.expire(now);
        let snapshot = &mut self.snapshot;
        let previous = (snapshot.playback_state, snapshot.elapsed_ms);
        let mut track_changed = false;

        if let Some(item) = &update.media_item_attributes {
            for (field, value) in [
                (&mut snapshot.title, &item.media_item_title),
                (&mut snapshot.artist, &item.media_item_artist),
                (&mut snapshot.album, &item.media_item_album_title),
            ] {
                // Absent means unchanged; present but empty clears the field.
                if let Some(value) = value {
                    let value = sanitize(value);
                    track_changed |= *field != value;
                    *field = value;
                }
            }
            if let Some(duration) = item.media_item_playback_duration_in_milliseconds {
                snapshot.duration_ms = (duration != 0).then_some(duration);
            }
        }

        // A position belongs to the track it was reported for. Without a new
        // one, the previous track's position must not carry over.
        if track_changed {
            snapshot.elapsed_ms = None;
        }

        let mut elapsed_reported = false;
        if let Some(playback) = &update.playback_attributes {
            if let Some(status) = playback.playback_status {
                snapshot.playback_state = status.into();
            }
            if let Some(elapsed) = playback.playback_elapsed_time_in_milliseconds {
                snapshot.elapsed_ms = Some(elapsed);
                elapsed_reported = true;
            }
        }

        // Callers may pass merged state, which repeats an old position. Only move
        // the timestamp when something shows that the position is new.
        let position_is_new = track_changed || previous != (snapshot.playback_state, snapshot.elapsed_ms);
        if snapshot.elapsed_ms.is_none() {
            snapshot.sampled_at = None;
        } else if (elapsed_reported && position_is_new) || snapshot.sampled_at.is_none() {
            snapshot.sampled_at = Some(unix_ms);
        }
        self.alive_at = Some(now);
    }

    fn confirm_alive(&mut self, now: Instant) {
        self.expire(now);
        if self.alive_at.is_some() {
            self.alive_at = Some(now);
        }
    }

    fn snapshot(&mut self, now: Instant) -> NowPlayingSnapshot {
        self.expire(now);
        let mut snapshot = self.snapshot.clone();
        if let (Some(elapsed), Some(duration)) = (snapshot.elapsed_ms, snapshot.duration_ms) {
            snapshot.elapsed_ms = Some(elapsed.min(duration));
        }
        snapshot
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct NowPlayingStore {
    state: Arc<Mutex<State>>,
}

impl NowPlayingStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> NowPlayingReader {
        NowPlayingReader { state: self.state.clone() }
    }

    /// Accepts an iAP2 delta or an already merged update.
    pub fn apply(&self, update: &NowPlayingUpdate) {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        lock(&self.state).apply(update, Instant::now(), unix_ms);
    }

    /// The phone session is still up. Does not bring back discarded data.
    pub fn confirm_alive(&self) {
        lock(&self.state).confirm_alive(Instant::now());
    }

    pub fn clear(&self) {
        *lock(&self.state) = State::default();
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for NowPlayingStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct NowPlayingReader {
    state: Arc<Mutex<State>>,
}

impl NowPlayingReader {
    pub fn snapshot(&self) -> NowPlayingSnapshot {
        lock(&self.state).snapshot(Instant::now())
    }

    /// Allocation-free change fingerprint; expires stale metadata first.
    pub fn fingerprint(&self) -> u64 {
        let mut state = lock(&self.state);
        state.expire(Instant::now());
        state.snapshot.fingerprint()
    }
}

/// Invisible characters that can reorder or hide text. ZWJ and ZWNJ stay because
/// emoji and several scripts need them.
fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Drops control and hidden characters and cuts at a character boundary.
/// Line breaks and tabs become spaces so that words stay separated.
pub(crate) fn sanitize(raw: &str) -> Option<String> {
    let mut out = String::new();
    for c in raw.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c.is_control() || is_hidden(c) || (c == ' ' && out.is_empty()) {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_TEXT_BYTES {
            break;
        }
        out.push(c);
    }
    let kept = out.trim_end_matches([' ', '\u{200C}', '\u{200D}']).len();
    out.truncate(kept);
    // A string of joiners alone renders as nothing.
    (!out.chars().all(|c| matches!(c, '\u{200C}' | '\u{200D}'))).then_some(out)
}

#[cfg(test)]
mod tests {
    use catplay_csm::msg::{NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes};
    use serde::Deserialize;

    use super::*;

    fn track(title: &str, artist: &str, album: &str) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                media_item_artist: Some(artist.into()),
                media_item_album_title: Some(album.into()),
                media_item_playback_duration_in_milliseconds: Some(200_000),
                media_item_artwork_file_transfer_identifier: Some(129),
                ..Default::default()
            }),
            playback_attributes: None,
        }
    }

    fn playback(status: Option<PlaybackStatus>, elapsed: Option<u32>) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: None,
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: status,
                playback_elapsed_time_in_milliseconds: elapsed,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn truncates_on_utf8_boundaries() {
        for c in ['a', 'é', '€', '🎵'] {
            let out = sanitize(&c.to_string().repeat(1000)).unwrap();
            assert_eq!(out.len(), MAX_TEXT_BYTES / c.len_utf8() * c.len_utf8());
            assert!(out.chars().all(|x| x == c));
        }
        // The last character straddles the limit and is dropped whole.
        let raw = format!("{}é", "a".repeat(MAX_TEXT_BYTES - 1));
        assert_eq!(sanitize(&raw).unwrap(), "a".repeat(MAX_TEXT_BYTES - 1));
        // No dangling joiner or space at the cut.
        let raw = format!("{}\u{200D}xx", "a".repeat(MAX_TEXT_BYTES - 3));
        assert_eq!(sanitize(&raw).unwrap(), "a".repeat(MAX_TEXT_BYTES - 3));
    }

    #[test]
    fn strips_control_and_bidi_characters() {
        let raw = " \u{FEFF}a\0\u{1b}[31m\u{7f}\u{85}\u{202E}b\u{2066}\u{2069}\u{200F}\u{061C}c\r\n\td\u{2028}e ";
        assert_eq!(sanitize(raw).unwrap(), "a[31m bc   d e");
        assert_eq!(sanitize("👩\u{200D}🚀").unwrap(), "👩\u{200D}🚀");
        for empty in ["", "   ", "\0\u{202E}\n", "\u{200D}\u{200C}"] {
            assert_eq!(sanitize(empty), None, "{empty:?}");
        }
    }

    #[test]
    fn deltas_change_only_reported_fields() {
        let now = Instant::now();
        let mut state = State::default();
        state.apply(&track("Song", "Band", "Record"), now, 1);
        state.apply(&playback(Some(PlaybackStatus::SeekForward), Some(5_000)), now, 2);
        state.apply(&playback(Some(PlaybackStatus::Paused), None), now, 3);
        let s = state.snapshot(now);
        assert_eq!((s.title(), s.artist(), s.album()), (Some("Song"), Some("Band"), Some("Record")));
        assert_eq!(s.playback_state(), PlaybackState::Paused);
        assert_eq!(
            (s.duration_ms(), s.elapsed_ms(), s.sampled_at()),
            (Some(200_000), Some(5_000), Some(2))
        );

        let mut update = track("", "Band", "Record");
        let item = update.media_item_attributes.as_mut().unwrap();
        item.media_item_playback_duration_in_milliseconds = Some(0);
        state.apply(&update, now, 4);
        let s = state.snapshot(now);
        assert_eq!((s.title(), s.duration_ms()), (None, None));
    }

    #[test]
    fn track_change_without_elapsed_time_clears_position() {
        let now = Instant::now();
        let mut state = State::default();
        state.apply(&track("Song A", "Band", "Record"), now, 1);
        state.apply(&playback(Some(PlaybackStatus::Playing), Some(5_000)), now, 2);
        assert_eq!(state.snapshot(now).elapsed_ms(), Some(5_000));

        // The next track arrives without a position, so none may be carried over.
        state.apply(&track("Song B", "Band", "Record"), now, 3);
        let s = state.snapshot(now);
        assert_eq!(s.title(), Some("Song B"));
        assert_eq!((s.elapsed_ms(), s.sampled_at()), (None, None));
    }

    #[test]
    fn track_change_with_elapsed_time_uses_the_new_position() {
        let now = Instant::now();
        let mut state = State::default();
        state.apply(&track("Song A", "Band", "Record"), now, 1);
        state.apply(&playback(Some(PlaybackStatus::Playing), Some(5_000)), now, 2);

        let mut next = track("Song B", "Band", "Record");
        next.playback_attributes = playback(None, Some(1_000)).playback_attributes;
        state.apply(&next, now, 3);
        let s = state.snapshot(now);
        assert_eq!((s.elapsed_ms(), s.sampled_at()), (Some(1_000), Some(3)));
    }

    #[test]
    fn repeated_merged_state_keeps_the_sample_time() {
        let now = Instant::now();
        let mut state = State::default();
        let mut merged = track("Song", "Band", "Record");
        merged.playback_attributes = playback(Some(PlaybackStatus::Playing), Some(5_000)).playback_attributes;
        state.apply(&merged, now, 1);
        state.apply(&merged, now, 2);
        assert_eq!(state.snapshot(now).sampled_at(), Some(1));
        state.apply(&playback(None, Some(6_000)), now, 3);
        assert_eq!(state.snapshot(now).sampled_at(), Some(3));
        // Output never reports a position past the end.
        state.apply(&playback(None, Some(900_000)), now, 4);
        assert_eq!(state.snapshot(now).elapsed_ms(), Some(200_000));
    }

    #[test]
    fn disconnect_clears_every_reader() {
        let store = NowPlayingStore::new();
        let reader = store.reader();
        let other = reader.clone();
        store.apply(&track("Song", "Band", "Record"));
        assert_eq!(other.snapshot().title(), Some("Song"));
        store.clear();
        store.confirm_alive();
        assert_eq!(reader.snapshot(), NowPlayingSnapshot::default());

        store.apply(&playback(Some(PlaybackStatus::Playing), None));
        assert_eq!(reader.snapshot().title(), None, "old track must not return");
        store.apply(&track("Next", "Band", "Record"));
        drop(store);
        assert_eq!(other.snapshot(), NowPlayingSnapshot::default());
    }

    #[test]
    fn stale_data_is_discarded_unless_confirmed() {
        let start = Instant::now();
        let tick = Duration::from_millis(1);
        let mut state = State::default();
        state.apply(&track("Song", "Band", "Record"), start, 1);
        assert_eq!(state.snapshot(start + STALE_AFTER).title(), Some("Song"));

        state.confirm_alive(start + STALE_AFTER);
        let confirmed = start + STALE_AFTER * 2;
        assert_eq!(state.snapshot(confirmed).title(), Some("Song"));
        assert_eq!(state.snapshot(confirmed + tick), NowPlayingSnapshot::default());

        // Neither a late confirmation nor a partial delta revives old text.
        state.apply(&track("Song", "Band", "Record"), start, 1);
        state.confirm_alive(start + STALE_AFTER + tick);
        state.apply(&playback(Some(PlaybackStatus::Playing), None), start + STALE_AFTER + tick, 2);
        assert_eq!(state.snapshot(start + STALE_AFTER + tick).title(), None);
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Document {
        schema_version: u8,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        playback_state: String,
        duration_ms: Option<u32>,
        elapsed_ms: Option<u32>,
        sampled_at: Option<u64>,
    }

    #[test]
    fn json_round_trips_without_artwork() {
        let now = Instant::now();
        let mut state = State::default();
        state.apply(&track("Sŏng \"1\" \\", "Band", "Record"), now, 1);
        state.apply(&playback(Some(PlaybackStatus::Playing), Some(5_000)), now, 1_700_000_000_000);
        let parsed: Document = serde_json::from_str(&state.snapshot(now).to_json().unwrap()).unwrap();
        assert_eq!(
            parsed,
            Document {
                schema_version: 1,
                title: Some("Sŏng \"1\" \\".into()),
                artist: Some("Band".into()),
                album: Some("Record".into()),
                playback_state: "playing".into(),
                duration_ms: Some(200_000),
                elapsed_ms: Some(5_000),
                sampled_at: Some(1_700_000_000_000),
            }
        );
        assert_eq!(
            NowPlayingSnapshot::default().to_json().unwrap(),
            r#"{"schema_version":1,"title":null,"artist":null,"album":null,"playback_state":"unknown","duration_ms":null,"elapsed_ms":null,"sampled_at":null}"#
        );
    }

    #[test]
    fn json_and_debug_stay_bounded_and_redacted() {
        let now = Instant::now();
        let mut state = State::default();
        let worst = "\"".repeat(10_000);
        state.apply(&track(&worst, &worst, &worst), now, u64::MAX);
        state.apply(&playback(Some(PlaybackStatus::Stopped), Some(u32::MAX)), now, u64::MAX);
        assert!(state.snapshot(now).to_json().unwrap().len() <= MAX_JSON_BYTES);

        state.apply(&track("secret-title", "secret-artist", "secret-album"), now, 1);
        assert!(!format!("{:?}", state.snapshot(now)).contains("secret"));
    }
}
