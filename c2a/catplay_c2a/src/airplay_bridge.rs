//! Compose the authenticated source and a fresh, exclusive car screen TCP
//! transport. The live display owner must negotiate and transfer ownership
//! of that transport before constructing this bridge. No live caller yet.
use crate::{
    airplay::{Authority, Error, Invalidation, ScreenWireWriter, WriteIdentity, WriteProgress},
    airplay_adapter::{H264Capabilities, prepare_video},
    airplay_authenticated::{AuthenticatedMirrorSocket, SocketPoll},
};
use catplay_carplay::{
    clock::MediaClockBox,
    screen::{ScreenFrame, ScreenFrameCodec},
};
use std::{
    net::TcpStream,
    time::{Duration, Instant},
};

const MAX_BATCH: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgePoll {
    pub input: SocketPoll,
    pub output: WriteProgress,
}

/// Exclusively owns both sockets and the car-facing cipher state. The
/// scheduler must drive this while idle, serialize authority updates
/// with poll, and arrange a new car screen negotiation before returning
/// to CarPlay/overlay after shutdown. Shutdown alone is NOT proof that
/// the head unit cleared its display.
pub struct AuthenticatedMirrorBridge {
    source: AuthenticatedMirrorSocket,
    writer: ScreenWireWriter,
    codec: Option<ScreenFrameCodec>,
    clock: MediaClockBox,
    capabilities: H264Capabilities,
    latency: Duration,
    epoch: u64,
    configured: bool,
    started: bool,
    lease: Option<catplay_carplay::carplay_tx::ExclusiveScreenLease>,
    audio: Option<crate::airplay_audio_bridge::NativeAudioBridge>,
}

impl AuthenticatedMirrorBridge {
    /// The caller supplies the fresh screen stream's negotiated codec and
    /// socket together, not a copy of an existing active CarPlay cipher.
    /// No other task may hold a duplicate socket or write on this stream.
    pub fn new(
        mut source: AuthenticatedMirrorSocket,
        car_socket: TcpStream,
        codec: ScreenFrameCodec,
        clock: MediaClockBox,
        capabilities: H264Capabilities,
        latency: Duration,
    ) -> Result<Self, Error> {
        let epoch = source.epoch();
        if source.terminal().is_some() {
            source.revoke();
            let _ = car_socket.shutdown(std::net::Shutdown::Both);
            return Err(Error::Permission);
        }
        let writer = ScreenWireWriter::adopt(car_socket, epoch)?;
        Ok(Self {
            source,
            writer,
            codec: Some(codec),
            clock,
            capabilities,
            latency,
            epoch,
            configured: false,
            started: false,
            lease: None,
            audio: None,
        })
    }

    /// Adopt the transmitter-negotiated exclusive lease. Its shutdown
    /// FD cannot write, and release follows actual writer closure.
    pub fn from_transport(
        source: AuthenticatedMirrorSocket,
        transport: catplay_carplay::carplay_tx::ExclusiveScreenTransport,
        capabilities: H264Capabilities,
        latency: Duration,
    ) -> Result<Self, Error> {
        let mut bridge = Self::new(source, transport.socket, transport.codec, transport.clock, capabilities, latency)?;
        bridge.lease = Some(transport.lease);
        Ok(bridge)
    }

    /// Attach only a verified companion from the same exact control
    /// session and authority generation, with both exclusive car leases.
    /// Failure is terminal; never switch silently to video-only after
    /// attempting to attach an audio stream. No default runtime caller.
    pub fn attach_audio(&mut self, mut audio: crate::airplay_audio_bridge::NativeAudioBridge) -> Result<(), Error> {
        let valid = !self.started
            && self.audio.is_none()
            && self
                .lease
                .as_ref()
                .is_some_and(|lease| audio.matches_screen(lease))
            && self.terminal().is_none()
            && self
                .source
                .control_trust()
                .zip(self.source.authority_feed())
                .is_some_and(|(control, authority)| audio.belongs_to(control, authority, self.epoch));
        if !valid {
            audio.revoke();
            self.revoke();
            return Err(Error::Permission);
        }
        if let Err(e) = audio.tick() {
            self.revoke();
            return Err(e);
        }
        self.audio = Some(audio);
        Ok(())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn terminal(&self) -> Option<Invalidation> {
        self.source.terminal()
    }

    pub fn revoke(&mut self) -> Invalidation {
        if let Some(mut audio) = self.audio.take() {
            audio.revoke();
        }
        self.writer.close();
        self.codec.take();
        self.lease.take();
        self.source.revoke()
    }

    pub fn update_authority(&mut self, authority: Authority) -> Result<(), Error> {
        let result = self.source.update_authority(authority, Instant::now());
        if self.source.terminal().is_some() {
            self.revoke();
        }
        result
    }

    /// Exactly one source poll and at most one actual nonblocking car
    /// write. Check authority again after serialization, immediately
    /// before each syscall. Do not acknowledge a frame at enqueue.
    pub fn poll(&mut self) -> Result<BridgePoll, Error> {
        self.started = true;
        let result = self.poll_inner();
        if result.is_err() {
            self.revoke();
        }
        result
    }

    fn poll_inner(&mut self) -> Result<BridgePoll, Error> {
        // Validate both owners even when idle. Do not emit video after
        // an already-observed audio failure (or audio after video EOF).
        self.source.tick(Instant::now())?;
        if self.lease.as_ref().is_some_and(|l| !l.is_live()) {
            return Err(Error::Permission);
        }
        if let Some(audio) = self.audio.as_mut() {
            audio.tick()?;
        }
        let input = self.source.poll(Instant::now())?;
        if input == SocketPoll::Eof {
            self.revoke();
            return Ok(BridgePoll {
                input,
                output: WriteProgress::Idle,
            });
        }
        // Output encodes in our local sender domain. Only the input
        // (remote sender) clock must be synchronized.
        if !self.writer.has_pending() {
            if let Some(frame) = self.source.take(Instant::now())? {
                let identity = WriteIdentity {
                    epoch: frame.epoch,
                    pts: frame.pts,
                };
                if identity.epoch != self.epoch {
                    return Err(Error::Epoch);
                }
                self.source
                    .check_write(identity.epoch, identity.pts, Instant::now())?;
                let prepared = prepare_video(frame, self.capabilities, self.latency)?;
                let config = prepared.frame.config.as_ref().ok_or(Error::Configuration)?;
                let mut wire = Vec::new();
                let codec = self.codec.as_mut().ok_or(Error::Epoch)?;
                if !self.configured {
                    let config_frame = ScreenFrame::config(config);
                    if config_frame.data.is_empty() {
                        return Err(Error::Configuration);
                    }
                    encode_bounded(codec, config_frame, &mut wire)?;
                }
                let picture = ScreenFrame::video_proxied(prepared.frame, 4, self.clock.as_ref()).map_err(|_| Error::Nal)?;
                encode_bounded(codec, picture, &mut wire)?;
                // Encryption advances state; any failure below closes
                // the entire transport rather than dropping ciphertext.
                self.source
                    .check_write(identity.epoch, identity.pts, Instant::now())?;
                self.writer.stage(identity, wire)?;
                self.configured = true;
            }
        }
        let output = self.writer.flush(|identity, now| {
            if self.lease.as_ref().is_some_and(|l| !l.is_live())
                || self
                    .audio
                    .as_ref()
                    .is_some_and(|audio| !self.lease.as_ref().is_some_and(|l| audio.matches_screen(l)))
            {
                return Err(Error::Permission);
            }
            self.source.check_write(identity.epoch, identity.pts, now)
        })?;
        if let WriteProgress::Complete(identity) = output {
            self.source
                .acknowledge_release(identity.epoch, identity.pts)?;
        }
        if let Some(audio) = self.audio.as_mut() {
            audio.poll_guarded(|| self.lease.as_ref().is_some_and(|l| l.is_live()))?;
        }
        Ok(BridgePoll { input, output })
    }
}

fn encode_bounded(codec: &mut ScreenFrameCodec, frame: ScreenFrame, output: &mut Vec<u8>) -> Result<(), Error> {
    let mut failure = false;
    codec
        .encode_composite(frame, &mut |part| {
            if failure {
                return;
            }
            if output
                .len()
                .checked_add(part.len())
                .is_none_or(|n| n > MAX_BATCH)
                || output.try_reserve_exact(part.len()).is_err()
                || output.capacity() > MAX_BATCH
            {
                failure = true;
                return;
            }
            output.extend_from_slice(&part);
        })
        .map_err(|_| Error::Header)?;
    if failure { Err(Error::Budget) } else { Ok(()) }
}

impl Drop for AuthenticatedMirrorBridge {
    fn drop(&mut self) {
        self.revoke();
    }
}
