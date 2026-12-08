use super::MediaPeerBinding;
use std::{
    net::TcpStream,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use catplay_tokio::{CItem, TcpSession, TcpSink};
use catplay_util::{AsyncShutdown, EventSleeper};
use log::{debug, trace, warn};

use crate::{
    cipher::AirPlayStreamEncryption,
    clock::MediaClockBox,
    rtsp_frame::{RtspError, RtspResult},
    screen::{ScreenFlag, ScreenFrameCodec, ScreenFrameCodecFlags, ScreenOpCode, rx::screen_rx_sink::ScreenReceiverSinkBox},
    video::{AvccConfigExtended, bitstream_stats::BitstreamStats},
};

pub struct ScreenReceiverSession {
    cipher: AirPlayStreamEncryption,
    stream_connection_id: u64,
    peer_binding: Option<MediaPeerBinding>,

    clock: MediaClockBox,
    sink: ScreenReceiverSinkBox,
    video_latency: Duration,
    config: Option<AvccConfigExtended>,
    bitstream_trace: bool,
    bitstream: Option<BitstreamStats>,
    prev_frame: Option<Instant>,
    start: Instant,
    negative_ahead_frames: u32,
    late_frames: u32,
    display_delta_ms: i64,
}

impl ScreenReceiverSession {
    pub fn new(
        cipher: AirPlayStreamEncryption,
        stream_connection_id: u64,
        video_latency: Duration,
        sink: ScreenReceiverSinkBox,
        clock: MediaClockBox,
    ) -> Self {
        Self {
            cipher,
            stream_connection_id,
            peer_binding: None,
            config: None,
            bitstream_trace: std::env::var_os("CATPLAY_BITSTREAM_TRACE").is_some_and(|v| v == "1"),
            bitstream: None,
            video_latency,
            sink,
            clock,
            prev_frame: None,
            start: Instant::now(),
            negative_ahead_frames: 0,
            late_frames: 0,
            display_delta_ms: 0,
        }
    }

    /// Opt-in for an authenticated receiver. Require AEAD and disable
    /// the existing best-effort Poly1305 skip, even when the Cargo
    /// feature enables it for legacy CarPlay. Endpoint match alone is
    /// not sufficient to authenticate media.
    pub fn with_authenticated_peer(mut self, binding: MediaPeerBinding) -> RtspResult<Self> {
        if !matches!(self.cipher, AirPlayStreamEncryption::ChaCha { .. }) {
            return Err(RtspError::NotEncrypted);
        }
        self.peer_binding = Some(binding);
        Ok(self)
    }
}

#[async_trait]
impl TcpSession for ScreenReceiverSession {
    type Codec = ScreenFrameCodec;
    type Error = RtspError;

    fn init_stream(&mut self, stream: &mut TcpStream) -> RtspResult<()> {
        if let Some(binding) = self.peer_binding {
            if !binding.matches(stream.local_addr()?, stream.peer_addr()?) {
                return Err(RtspError::ProtocolViolation("screen socket peer differs from control connection"));
            }
        }
        Ok(())
    }

    fn init_codec(&mut self) -> RtspResult<ScreenFrameCodec> {
        let mut flags = ScreenFrameCodecFlags::crate_defaults();
        if self.peer_binding.is_some() {
            flags.remove(ScreenFrameCodecFlags::PreferPolySkip);
        }
        Ok(ScreenFrameCodec::new_with_flags(
            self.cipher,
            self.stream_connection_id,
            true,
            flags,
        ))
    }

    async fn on_msg(&mut self, _sink: &mut dyn TcpSink<Self>, msg: CItem<Self::Codec>) -> RtspResult<()> {
        debug!("Received screen frame: {:?} {:?}", msg.header, msg.flags());

        match msg.header.opcode {
            ScreenOpCode::VideoFrame => {
                let Some(config) = self.config.as_ref() else {
                    return Err(RtspError::ProtocolViolation("received VideoFrame before VideoConfig"));
                };

                let _respect_timestamps = config.respect_timestamps;

                if !self.clock.is_synchronized() {
                    warn!("Received video frame before media clock was synchronized! Using pts = Instant::now()");
                }

                let frame = msg
                    .video_decode(config, self.clock.as_ref())
                    .map_err(|e| RtspError::ProtocolViolationString(format!("failed to scan NAL offsets in VideoFrame: {e:?}")))?
                    .ok_or(RtspError::Empty)?;

                let pts_decoded = frame.pts.decode();
                let display_ticks = frame.pts.0;
                let now = Instant::now();
                let video_latency_ms = self.video_latency.as_millis() as i64;

                let display_vs_now_ms = if display_ticks >= now {
                    display_ticks.saturating_duration_since(now).as_millis() as i64
                } else {
                    self.negative_ahead_frames = self.negative_ahead_frames.saturating_add(1);
                    -(now.saturating_duration_since(display_ticks).as_millis() as i64)
                };
                self.display_delta_ms = video_latency_ms - display_vs_now_ms;

                if self.display_delta_ms >= (2 * video_latency_ms) {
                    self.late_frames = self.late_frames.saturating_add(1);

                    warn!(
                        "Late frame ({} ms, {} total late frames, negativeAheadFrames={})",
                        self.display_delta_ms, self.late_frames, self.negative_ahead_frames
                    );
                }

                let recv_delta = match self.prev_frame {
                    None => {
                        let first_frame_took = now.saturating_duration_since(self.start);
                        warn!("Received first video frame after {first_frame_took:?}");
                        None
                    }
                    Some(v) => Some(now.saturating_duration_since(v)),
                };

                debug!("Decoded video frame pts={pts_decoded} recv_delta={recv_delta:?}");

                if frame.is_known_keyframe() {
                    warn!("Received keyframe");
                }

                if let Some(stats) = self.bitstream.as_mut() {
                    if let Some(chunks) = frame.nal_offsets.as_ref() {
                        for c in chunks {
                            if let Some(nal) = c.prefix_start.checked_add(c.prefix_len)
                                .and_then(|start| start.checked_add(c.data_size).and_then(|end| frame.data.get(start..end))) {
                                stats.observe_nal(nal);
                            }
                        }
                        stats.observe(chunks.iter().filter_map(|c| {
                            let start = c.prefix_start.checked_add(c.prefix_len)?;
                            let end = start.checked_add(c.data_size)?;
                            let nal = frame.data.get(start..end)?;
                            Some((*nal.first()?, nal.get(1).copied()))
                        }), frame.data.len(), frame.pts.0);
                        stats.log_if_due(now);
                    }
                }
                self.prev_frame.replace(now);
                self.sink.process_frame(frame).await?;
            }

            ScreenOpCode::VideoConfig => {
                if msg.flags().contains(ScreenFlag::ClearScreen) {
                    warn!("Ignoring ScreenFlag::ClearScreen");
                    return Ok(());
                }
                let config = msg.config_decode(self.video_latency);
                let Some(config) = config else {
                    return Err(RtspError::ProtocolViolation("received unparsable VideoConfig frame"));
                };

                debug!("Received VideoConfig: {config:?}");

                if self.bitstream_trace && self.config.as_ref() != Some(&config) {
                    eprintln!("video_wire_config: codec={} width={} height={} parameter_set_bytes={} nal_length_size={}",
                        if config.hevc {"hevc"} else {"h264"}, config.width, config.height,
                        config.avcc.sps_pps.len(), config.avcc.nal_size_len);
                    // Limit config inspection independently of the video parser.
                    // No payloads or per-slice logs, and no extra work when disabled.
                    for chunk in crate::video::AnnexBIter::annexb(&config.avcc.sps_pps).take(64) {
                        let Ok(c) = chunk else { break; };
                        if let Some(nal) = c.prefix_start.checked_add(c.prefix_len)
                            .and_then(|start| start.checked_add(c.data_size).and_then(|end| config.avcc.sps_pps.get(start..end))) {
                            crate::video::topology::log_parameter_set(config.hevc, nal);
                        }
                    }
                    self.bitstream = Some(BitstreamStats::new(config.hevc));
                }
                self.sink.set_avcc_config(config.clone()).await?;
                self.config.replace(config);
            }

            ScreenOpCode::KeepAlive | ScreenOpCode::KeepAliveWithBody => {
                trace!("Received screen keep alive: opcode {:?}", msg.header.opcode);

                if let Some(stats) = msg.sender_stats_decode() {
                    debug!("Received screen sender stats: {stats:?}");
                }
            }
            _ => {
                debug!("Received unknown video frame: {:?}", msg.header);
            }
        }
        Ok(())
    }

    async fn on_eof(&mut self, status: Option<RtspError>) {
        warn!("Observed EOF on screen socket! {status:?}");
    }
}

impl EventSleeper for ScreenReceiverSession {}

impl AsyncShutdown for ScreenReceiverSession {
    async fn shutdown(&mut self) {
        self.sink.shutdown_pinned().await;
    }
}
