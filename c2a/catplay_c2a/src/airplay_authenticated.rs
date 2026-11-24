//! Authenticated ChaCha media admission. No runtime listener is enabled.
use crate::airplay::{Authority, Error, Invalidation, SessionConfig, TimedFrame, VideoSession};
use crate::airplay_adapter::checked_remote_pts;
use bytes::BytesMut;
use catplay_carplay::clock::MediaClockBox;
use catplay_carplay::screen::{AuthenticatedScreenDecoder, RestrictedScreenEvent};
use std::time::{Duration, Instant};

/// Exactly one consumed record, or a partial record awaiting more bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticatedMirrorEvent {
    Pending,
    Configured,
    PictureQueued,
    PictureDropped,
    Ignored,
}

/// Separate AEAD receive path: do not feed ChaCha records into the
/// legacy AES-shaped MirrorMedia callback. A trusted owner must bind
/// the authenticated control/socket pair, drive timers, and close/reset
/// the transport on terminal state. No runtime call site is enabled.
pub struct AuthenticatedMirrorIngress {
    decoder: AuthenticatedScreenDecoder,
    clock: MediaClockBox,
    video: VideoSession,
    epoch: u64,
    max_skew: Duration,
    configured: bool,
    partial_since: Option<Instant>,
    max_read_bytes: usize,
}

impl AuthenticatedMirrorIngress {
    pub fn new(
        config: SessionConfig,
        authority: Authority,
        now: Instant,
        shared_secret: [u8; 32],
        stream_id: u64,
        clock: MediaClockBox,
    ) -> Result<Self, Error> {
        // Fixed conservative wire budget; the native gate independently
        // enforces the caller's configured allocation/NAL limits.
        const MAX_PICTURE: usize = 512 * 1024;
        Ok(Self {
            decoder: AuthenticatedScreenDecoder::new(shared_secret, stream_id, MAX_PICTURE).map_err(|_| Error::Configuration)?,
            clock,
            video: VideoSession::new_native(config, authority, now)?,
            epoch: authority.epoch,
            max_skew: config.max_skew,
            configured: false,
            partial_since: None,
            max_read_bytes: MAX_PICTURE + 128 + 16 + 16384,
        })
    }

    pub fn terminal(&self) -> Option<Invalidation> {
        self.video.terminal()
    }
    pub fn revoke(&mut self) -> Invalidation {
        self.decoder.invalidate();
        self.video.revoke()
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        let result = self.video.tick(now).and_then(|()| {
            if self
                .partial_since
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(500))
            {
                Err(Error::Clock)
            } else {
                Ok(())
            }
        });
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn update_authority(&mut self, a: Authority, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        if a.epoch != self.epoch {
            return Err(Error::Epoch);
        }
        let result = self.video.update_authority(a, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    /// Process at most one complete record. Caller must cap socket reads
    /// before appending, immediately drain complete records, and never
    /// continue using the buffer after an error or suspension.
    pub fn decode(&mut self, input: &mut BytesMut, now: Instant) -> Result<AuthenticatedMirrorEvent, Error> {
        self.tick(now)?;
        let result = self.decode_inner(input, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    fn decode_inner(&mut self, input: &mut BytesMut, now: Instant) -> Result<AuthenticatedMirrorEvent, Error> {
        if input.len() > self.max_read_bytes {
            return Err(Error::Budget);
        }
        if !input.is_empty() {
            self.partial_since.get_or_insert(now);
        }
        let Some(event) = self.decoder.decode(input).map_err(|_| Error::Header)? else {
            return Ok(AuthenticatedMirrorEvent::Pending);
        };
        self.partial_since = if input.is_empty() { None } else { Some(now) };
        match event {
            RestrictedScreenEvent::Configuration(avcc) => {
                // Clear configuration is never evidence of authorization.
                // Require a fresh connection for any subsequent config.
                if self.configured {
                    return Err(Error::Configuration);
                }
                self.video.configure_native(self.epoch, &avcc, now)?;
                self.configured = true;
                Ok(AuthenticatedMirrorEvent::Configured)
            }
            RestrictedScreenEvent::Picture(picture) => {
                if !self.configured {
                    return Err(Error::Configuration);
                }
                let pts = checked_remote_pts(self.clock.as_ref(), picture.timestamp(), now, self.max_skew)?;
                let data = picture.into_payload();
                // Explicit bounded copy: split BytesMut can share the
                // underlying socket read allocation. Avoid retaining it.
                let mut owned = Vec::new();
                owned
                    .try_reserve_exact(data.len())
                    .map_err(|_| Error::Budget)?;
                owned.extend_from_slice(&data);
                let queued = self.video.push_native(self.epoch, owned, pts, now)?;
                Ok(if queued {
                    AuthenticatedMirrorEvent::PictureQueued
                } else {
                    AuthenticatedMirrorEvent::PictureDropped
                })
            }
            RestrictedScreenEvent::Ignored => Ok(AuthenticatedMirrorEvent::Ignored),
            RestrictedScreenEvent::Suspended => {
                self.revoke();
                Err(Error::Permission)
            }
        }
    }
    /// EOF is terminal; a partial record is an additional framing error.
    pub fn finish(&mut self, input: &mut BytesMut) -> Result<(), Error> {
        let truncated = !input.is_empty() || self.partial_since.is_some();
        input.clear();
        self.revoke();
        if truncated { Err(Error::Header) } else { Ok(()) }
    }

    /// Maximum bytes that may be buffered by the socket owner.
    pub fn read_budget(&self) -> usize {
        self.max_read_bytes
    }

    pub fn take(&mut self, now: Instant) -> Result<Option<TimedFrame>, Error> {
        self.tick(now)?;
        let result = self.video.take(now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn check_write(&mut self, epoch: u64, pts: Instant, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        let result = self.video.check_write(epoch, pts, now);
        if result.is_err() {
            self.revoke();
        }
        result
    }
    pub fn acknowledge_release(&mut self, epoch: u64, pts: Instant) -> Result<(), Error> {
        self.video.acknowledge_release(epoch, pts)
    }
}
