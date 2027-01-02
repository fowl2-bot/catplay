//! Bounded, in-memory album art for iAP2 `NowPlayingUpdate`
//! `media_item_artwork_file_transfer_identifier` transfers.
//!
//! One [`AlbumArtStore`] is owned by whoever reads the phone's iAP2 session and
//! hands out cloneable [`AlbumArtReader`]s. Artwork is held only in memory and
//! is bounded to [`MAX_ARTWORK_BYTES`]. Only JPEG and PNG payloads are accepted,
//! verified by their magic bytes. Nothing is written to disk.
//!
//! Every [`AlbumArtStore::begin_track`] advances a generation and clears the
//! previous track's artwork. A transfer carries both its `transfer_id` and the
//! generation it was offered for, so a late completion from an older track can
//! never overwrite a newer track's artwork, even when the phone reuses a
//! transfer identifier. The producer must call [`AlbumArtStore::clear`] on
//! session end; dropping the store also clears its state.
//!
//! Raw artwork bytes are never logged. `Debug` exposes only format, byte length
//! and transfer identifier metadata. Synchronisation uses a plain `Mutex` and
//! no 64-bit atomics, keeping the store safe for MIPS32 targets.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::fingerprint::Fingerprint;

/// Maximum accepted artwork payload, in bytes (256 KiB).
pub const MAX_ARTWORK_BYTES: usize = 256 * 1024;

pub const MIME_JPEG: &str = "image/jpeg";
pub const MIME_PNG: &str = "image/png";

const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];
const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// Why an artwork transfer was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumArtError {
    /// The transfer belongs to an older (or cleared) track generation.
    StaleGeneration,
    /// The current track did not advertise this transfer identifier.
    UnexpectedTransferId,
    /// The payload exceeds [`MAX_ARTWORK_BYTES`].
    TooLarge,
    /// The payload is empty, too short, or not JPEG/PNG.
    InvalidImageMagic,
}

/// Immutable copy of the current artwork. The bytes are never printed by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct AlbumArtSnapshot {
    mime: &'static str,
    bytes: Arc<[u8]>,
    transfer_id: u8,
    generation: u64,
}

impl AlbumArtSnapshot {
    /// `image/jpeg` or `image/png`.
    pub fn mime(&self) -> &'static str {
        self.mime
    }

    /// Raw image bytes. Callers must not log or persist them.
    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_ref()
    }

    /// iAP2 artwork file transfer identifier this image arrived on.
    pub fn transfer_id(&self) -> u8 {
        self.transfer_id
    }

    /// Track generation this image belongs to.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Lightweight change fingerprint: generation, transfer id and byte length.
    /// Never reads or hashes the raw artwork payload.
    pub fn fingerprint(&self) -> u64 {
        let mut fp = Fingerprint::new();
        fp.u64(self.generation);
        fp.u8(self.transfer_id);
        fp.u64(self.bytes.len() as u64);
        fp.finish()
    }
}

impl fmt::Debug for AlbumArtSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlbumArtSnapshot")
            .field("mime", &self.mime)
            .field("byte_len", &self.bytes.len())
            .field("transfer_id", &self.transfer_id)
            .finish()
    }
}

#[derive(Default)]
struct State {
    artwork: Option<AlbumArtSnapshot>,
    expected_transfer_id: Option<u8>,
    generation: u64,
}

fn detect_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&JPEG_MAGIC) {
        Some(MIME_JPEG)
    } else if bytes.starts_with(&PNG_MAGIC) {
        Some(MIME_PNG)
    } else {
        None
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct AlbumArtStore {
    state: Arc<Mutex<State>>,
}

impl AlbumArtStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> AlbumArtReader {
        AlbumArtReader { state: self.state.clone() }
    }

    /// Starts a new track generation, clearing any previous artwork and
    /// invalidating in-flight transfers. `artwork_transfer_id` is the value from
    /// `NowPlayingUpdate`; `None` means this track advertises no artwork.
    /// Returns the generation token to pass with that track's transfer.
    pub fn begin_track(&self, artwork_transfer_id: Option<u8>) -> u64 {
        let mut state = lock(&self.state);
        state.generation = state.generation.saturating_add(1);
        state.expected_transfer_id = artwork_transfer_id;
        state.artwork = None;
        state.generation
    }

    /// Accepts a complete artwork transfer for the current track.
    ///
    /// On rejection the existing artwork is left untouched.
    pub fn accept_artwork(&self, transfer_id: u8, generation: u64, bytes: &[u8]) -> Result<AlbumArtSnapshot, AlbumArtError> {
        let mut state = lock(&self.state);
        if generation != state.generation {
            return Err(AlbumArtError::StaleGeneration);
        }
        if state.expected_transfer_id != Some(transfer_id) {
            return Err(AlbumArtError::UnexpectedTransferId);
        }
        if bytes.len() > MAX_ARTWORK_BYTES {
            return Err(AlbumArtError::TooLarge);
        }
        let mime = detect_mime(bytes).ok_or(AlbumArtError::InvalidImageMagic)?;
        let snapshot = AlbumArtSnapshot {
            mime,
            bytes: Arc::from(bytes),
            transfer_id,
            generation,
        };
        state.artwork = Some(snapshot.clone());
        Ok(snapshot)
    }

    /// Discard the current image but keep the offered transfer id and
    /// generation, so a late completion for the same offer can still be
    /// accepted or rejected by its generation.
    pub fn invalidate_artwork(&self) {
        lock(&self.state).artwork = None;
    }

    /// Session ended or was reset: discard artwork and reject old transfers.
    pub fn clear(&self) {
        let mut state = lock(&self.state);
        let generation = state.generation.saturating_add(1);
        *state = State {
            generation,
            ..State::default()
        };
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for AlbumArtStore {
    fn drop(&mut self) {
        self.clear();
    }
}

impl fmt::Debug for AlbumArtStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let artwork = lock(&self.state).artwork.clone();
        f.debug_struct("AlbumArtStore")
            .field("artwork", &artwork)
            .finish()
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct AlbumArtReader {
    state: Arc<Mutex<State>>,
}

impl AlbumArtReader {
    pub fn snapshot(&self) -> Option<AlbumArtSnapshot> {
        lock(&self.state).artwork.clone()
    }

    /// Lightweight change fingerprint covering the store generation and the
    /// current snapshot metadata without copying artwork bytes.
    pub fn fingerprint(&self) -> u64 {
        let state = lock(&self.state);
        let mut fp = Fingerprint::new();
        fp.u64(state.generation);
        fp.option(state.artwork.as_ref(), |fp, art| fp.u64(art.fingerprint()));
        fp.finish()
    }
}

impl fmt::Debug for AlbumArtReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlbumArtReader")
            .field("artwork", &self.snapshot())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET_MARKER: &[u8] = b"SECRET_ALBUM_ART_PAYLOAD";

    fn jpeg() -> Vec<u8> {
        let mut bytes = JPEG_MAGIC.to_vec();
        bytes.extend_from_slice(SECRET_MARKER);
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        bytes
    }

    fn png() -> Vec<u8> {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(SECRET_MARKER);
        bytes.extend_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
        bytes
    }

    fn max_sized(prefix: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; MAX_ARTWORK_BYTES];
        bytes[..prefix.len()].copy_from_slice(prefix);
        bytes
    }

    #[test]
    fn accepts_valid_jpeg_and_png() {
        let store = AlbumArtStore::new();
        let reader = store.reader();

        let jpeg = jpeg();
        let generation = store.begin_track(Some(129));
        let snapshot = store.accept_artwork(129, generation, &jpeg).unwrap();
        assert_eq!(snapshot.mime(), MIME_JPEG);
        assert_eq!(snapshot.bytes(), jpeg.as_slice());
        assert_eq!(snapshot.transfer_id(), 129);
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(reader.snapshot(), Some(snapshot));

        let png = png();
        let generation = store.begin_track(Some(7));
        let snapshot = store.accept_artwork(7, generation, &png).unwrap();
        assert_eq!(snapshot.mime(), MIME_PNG);
        assert_eq!(snapshot.bytes(), png.as_slice());
        assert_eq!(snapshot.transfer_id(), 7);
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(reader.snapshot(), Some(snapshot));
    }

    #[test]
    fn accepts_exact_size_limit() {
        let store = AlbumArtStore::new();
        let generation = store.begin_track(Some(1));
        let jpeg = max_sized(&JPEG_MAGIC);
        assert_eq!(jpeg.len(), MAX_ARTWORK_BYTES);
        let snapshot = store.accept_artwork(1, generation, &jpeg).unwrap();
        assert_eq!(snapshot.bytes().len(), MAX_ARTWORK_BYTES);
        assert_eq!(snapshot.mime(), MIME_JPEG);
    }

    #[test]
    fn rejects_invalid_magic() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let generation = store.begin_track(Some(3));

        for invalid in [
            Vec::new(),
            vec![0xFF],
            vec![0xFF, 0xD8],
            JPEG_MAGIC[..2].to_vec(),
            PNG_MAGIC[..7].to_vec(),
            b"GIF89a".to_vec(),
            b"BM".to_vec(),
            b"not an image".to_vec(),
            b"\x00\x00\x00\x00".to_vec(),
        ] {
            assert_eq!(
                store.accept_artwork(3, generation, &invalid),
                Err(AlbumArtError::InvalidImageMagic),
                "{invalid:?}"
            );
            assert_eq!(reader.snapshot(), None);
        }
    }

    #[test]
    fn rejects_oversized_artwork() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let generation = store.begin_track(Some(5));

        let mut oversized = max_sized(&JPEG_MAGIC);
        oversized.push(0);
        assert_eq!(oversized.len(), MAX_ARTWORK_BYTES + 1);
        assert_eq!(store.accept_artwork(5, generation, &oversized), Err(AlbumArtError::TooLarge));
        assert_eq!(reader.snapshot(), None);

        let mut oversized_png = PNG_MAGIC.to_vec();
        oversized_png.resize(MAX_ARTWORK_BYTES + 1, 0);
        assert_eq!(store.accept_artwork(5, generation, &oversized_png), Err(AlbumArtError::TooLarge));
        assert_eq!(reader.snapshot(), None);
    }

    #[test]
    fn stale_transfer_cannot_overwrite_newer_track() {
        let store = AlbumArtStore::new();
        let reader = store.reader();

        let old_generation = store.begin_track(Some(1));
        let old_jpeg = jpeg();
        let old = store.accept_artwork(1, old_generation, &old_jpeg).unwrap();
        assert_eq!(old.mime(), MIME_JPEG);

        let new_generation = store.begin_track(Some(2));
        let new_png = png();
        let newer = store.accept_artwork(2, new_generation, &new_png).unwrap();
        assert!(new_generation > old_generation);

        // Late completion of the old transfer with its old generation and id.
        assert_eq!(
            store.accept_artwork(1, old_generation, &old_jpeg),
            Err(AlbumArtError::StaleGeneration)
        );
        // Even with the current generation, the old transfer id is not current.
        assert_eq!(
            store.accept_artwork(1, new_generation, &old_jpeg),
            Err(AlbumArtError::UnexpectedTransferId)
        );
        assert_eq!(reader.snapshot(), Some(newer.clone()));

        // Reusing the same transfer id on a later track still rejects the old generation.
        let reused_generation = store.begin_track(Some(2));
        let latest_png = png();
        let latest = store
            .accept_artwork(2, reused_generation, &latest_png)
            .unwrap();
        assert!(reused_generation > new_generation);
        assert_eq!(
            store.accept_artwork(2, new_generation, &new_png),
            Err(AlbumArtError::StaleGeneration)
        );
        assert_eq!(reader.snapshot(), Some(latest));
    }

    #[test]
    fn rejects_transfer_without_advertised_artwork_or_wrong_id() {
        let store = AlbumArtStore::new();
        let jpeg = jpeg();

        // No track has advertised artwork yet.
        assert_eq!(store.accept_artwork(1, 0, &jpeg), Err(AlbumArtError::UnexpectedTransferId));

        let generation = store.begin_track(None);
        assert_eq!(store.accept_artwork(1, generation, &jpeg), Err(AlbumArtError::UnexpectedTransferId));

        let generation = store.begin_track(Some(2));
        assert_eq!(store.accept_artwork(1, generation, &jpeg), Err(AlbumArtError::UnexpectedTransferId));
        assert_eq!(store.reader().snapshot(), None);
    }

    #[test]
    fn rejected_transfer_preserves_existing_artwork() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let generation = store.begin_track(Some(4));
        let jpeg = jpeg();
        let accepted = store.accept_artwork(4, generation, &jpeg).unwrap();

        assert_eq!(
            store.accept_artwork(4, generation, b"not an image"),
            Err(AlbumArtError::InvalidImageMagic)
        );
        assert_eq!(reader.snapshot(), Some(accepted));
    }

    #[test]
    fn track_change_and_session_end_clear_artwork() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let first_generation = store.begin_track(Some(9));
        let jpeg = jpeg();
        store.accept_artwork(9, first_generation, &jpeg).unwrap();
        assert!(reader.snapshot().is_some());

        // Track change clears immediately and invalidates the old transfer.
        let second_generation = store.begin_track(None);
        assert_eq!(reader.snapshot(), None);
        assert_eq!(
            store.accept_artwork(9, first_generation, &jpeg),
            Err(AlbumArtError::StaleGeneration)
        );

        // Session end clears and invalidates the current track's transfer too.
        let third_generation = store.begin_track(Some(10));
        store.accept_artwork(10, third_generation, &png()).unwrap();
        assert!(reader.snapshot().is_some());
        store.clear();
        assert_eq!(reader.snapshot(), None);
        assert_eq!(
            store.accept_artwork(10, third_generation, &png()),
            Err(AlbumArtError::StaleGeneration)
        );
        let final_generation = store.begin_track(Some(10));
        assert!(final_generation > second_generation.max(third_generation));
    }

    #[test]
    fn drop_clears_shared_readers() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let generation = store.begin_track(Some(6));
        store.accept_artwork(6, generation, &jpeg()).unwrap();
        assert!(reader.snapshot().is_some());
        drop(store);
        assert_eq!(reader.snapshot(), None);
    }

    #[test]
    fn invalidate_clears_image_but_keeps_offer_generation() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let generation = store.begin_track(Some(4));
        store.accept_artwork(4, generation, &jpeg()).unwrap();
        assert!(reader.snapshot().is_some());

        store.invalidate_artwork();
        assert!(reader.snapshot().is_none());
        let accepted = store.accept_artwork(4, generation, &png()).unwrap();
        assert_eq!(accepted.mime(), MIME_PNG);
        assert_eq!(reader.snapshot(), Some(accepted));
    }

    #[test]
    fn generation_saturates_at_max() {
        let store = AlbumArtStore::new();
        lock(&store.state).generation = u64::MAX;
        assert_eq!(store.begin_track(Some(1)), u64::MAX);
        store.clear();
        assert_eq!(store.begin_track(Some(1)), u64::MAX);
    }

    #[test]
    fn debug_never_prints_raw_bytes() {
        let store = AlbumArtStore::new();
        let reader = store.reader();
        let jpeg = jpeg();
        let generation = store.begin_track(Some(7));
        let snapshot = store.accept_artwork(7, generation, &jpeg).unwrap();

        let snapshot_debug = format!("{snapshot:?}");
        assert_eq!(
            snapshot_debug,
            format!(
                "AlbumArtSnapshot {{ mime: \"image/jpeg\", byte_len: {}, transfer_id: 7 }}",
                jpeg.len()
            )
        );
        for debug in [snapshot_debug, format!("{store:?}"), format!("{reader:?}")] {
            assert!(!debug.contains("SECRET"), "{debug}");
            assert!(!debug.contains("222"), "{debug}");
            assert!(!debug.contains("173"), "{debug}");
            assert!(!debug.contains("190"), "{debug}");
            assert!(!debug.contains("239"), "{debug}");
            assert!(!debug.contains("0xde"), "{debug}");
        }
    }
}
