use std::time::Duration;

use catplay_carplay::{
    audio::{AudioPlayerBox, AudioRecorderBox, AudioStreamBasicDescription, BacklogTrim},
    carplay_tx::{AirPlayTransmitter, AirPlayTransmitterProxyRef},
    msg::{AudioFormat, AudioType, StreamType},
    rtsp_frame::{RtspError, RtspResult},
};
use log::{info, warn};

use crate::{
    audio_diagnostics::{audio_type_label, format_label, stream_type_label},
    proxy::{call_end_fade::CallEndSignal, pcm_proxy::PcmProxyPlayer},
    proxy_rpc::OutputLease,
};

fn rtsp_error_category(err: &RtspError) -> &'static str {
    match err {
        RtspError::Timeout => "timeout",
        RtspError::NotSupported => "not_supported",
        RtspError::Closed | RtspError::DisconnectNow => "closed",
        RtspError::StreamConflict(_) => "stream_conflict",
        RtspError::Busy => "busy",
        RtspError::Teardown => "teardown",
        RtspError::ProtocolViolationGeneric | RtspError::ProtocolViolation(_) | RtspError::ProtocolViolationString(_) => {
            "protocol_violation"
        }
        RtspError::Code(_) => "http_status",
        RtspError::Io(_) => "io",
        RtspError::Crypto(_) => "crypto",
        _ => "other",
    }
}

/// Music-only opt-in: a non-duplex media stream on a main stream
/// (MainAudio or MainHighAudio). Telephony, speech recognition, alerts,
/// microphone and alt audio are never trimmed. The environment is read per
/// stream setup.
fn music_backlog_trim(stream_type: StreamType, audio_type: AudioType, duplex: bool, trim: Option<BacklogTrim>) -> Option<BacklogTrim> {
    is_music(stream_type, audio_type, duplex).then_some(trim).flatten()
}

fn is_music(stream_type: StreamType, audio_type: AudioType, duplex: bool) -> bool {
    let main = matches!(stream_type, StreamType::MainAudio | StreamType::MainHighAudio);
    main && audio_type == AudioType::Media && !duplex
}

pub struct AudioProxyUtil;

impl AudioProxyUtil {
    pub(crate) async fn open_audio(
        car: AirPlayTransmitterProxyRef,
        _latency: Duration,
        mut stream_type: StreamType,
        audio_type: AudioType,
        audio_format: AudioFormat,
        pcm_format: AudioStreamBasicDescription,
        duplex: bool,
        audio_observer: Option<crate::status::AudioStatusHandle>,
        source: &OutputLease,
    ) -> RtspResult<(AudioPlayerBox<i16>, Option<AudioRecorderBox<i16>>)> {
        info!(
            "Audio proxy open: stream_type={} audio_type={} requested_format={} input={} latency_ms={}",
            stream_type_label(stream_type),
            audio_type_label(audio_type),
            format_label(audio_format),
            duplex,
            _latency.as_millis()
        );
        let pcm_audio_format = AudioFormat::try_from(pcm_format).map_err(|_| {
            warn!(
                "Audio proxy open failed: reason=unknown_pcm_format stream_type={} audio_type={} sample_rate={} channels={}",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                pcm_format.sample_rate,
                pcm_format.channels_per_frame
            );
            RtspError::Unknown
        })?;
        info!(
            "Audio proxy mapped pcm format: stream_type={} audio_type={} audio_format={} input={}",
            stream_type_label(stream_type),
            audio_type_label(audio_type),
            format_label(pcm_audio_format),
            duplex
        );

        // Open a proxy audio stream towards the car

        // The serialized car task must finish any released previous stream
        // before reusing its downstream stream type.
        car.drain_teardown_queue().await.map_err(|err| {
            warn!(
                "Audio proxy open failed: stage=drain_teardown reason={} stream_type={} audio_type={} input={}",
                rtsp_error_category(&err),
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                duplex
            );
            err
        })?;
        if source.retired() {
            warn!(
                "Audio proxy open failed: reason=source_retired stage=before_setup stream_type={} audio_type={} input={}",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                duplex
            );
            return Err(RtspError::Closed);
        }
        let audio_pair = PcmProxyPlayer::pair_with_audio(audio_observer.clone());
        let player_guard = audio_pair.0.revocation();
        source.register_audio(player_guard.clone()).map_err(|err| {
            warn!(
                "Audio proxy open failed: reason=route_unavailable stage=register_output stream_type={} audio_type={} input={}",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                duplex
            );
            err
        })?;
        let mut mic_player = None;
        let mut pending_mic = None;

        if duplex {
            // If audio type is Telephony or SpeechRecognition, open a duplex stream with a microphone too
            // in such case, `open_microphone` will follow `open_audio` (that order is a small implementation detail)
            // and we will have an instance of AudioRecorder to return as a microphone proxy
            let p = PcmProxyPlayer::pair();
            source.register_audio(p.0.revocation()).map_err(|err| {
                warn!(
                    "Audio proxy open failed: reason=route_unavailable stage=register_microphone stream_type={} audio_type={} input={}",
                    stream_type_label(stream_type),
                    audio_type_label(audio_type),
                    duplex
                );
                err
            })?;
            pending_mic.replace(Box::new(p.1) as _);
            mic_player.replace(Box::new(p.0) as _);
        }


        if stream_type == StreamType::MainHighAudio {
            stream_type = StreamType::MainAudio;
        }

        let mut pcm_latency = Duration::from_millis(32); // 75 too small
        if stream_type == StreamType::MainHighAudio {
            pcm_latency = Duration::from_millis(75);
        }
        let backlog_trim = music_backlog_trim(stream_type, audio_type, duplex, BacklogTrim::from_env());
        info!(
            "Audio proxy music low latency: stream_type={} audio_type={} enabled={} target_ms={}",
            stream_type_label(stream_type),
            audio_type_label(audio_type),
            backlog_trim.is_some(),
            backlog_trim.map(|trim| trim.target.as_millis()).unwrap_or(0)
        );

        let guard_fut = car.setup_audio(
            pcm_latency,
            stream_type,
            pcm_audio_format,
            audio_type,
            mic_player,
            Box::new(
                audio_pair
                    .1
                    .with_backlog_trim(backlog_trim)
                    .with_call_end_fade(is_music(stream_type, audio_type, duplex).then(CallEndSignal::shared)),
            ),
        );

        let guard = guard_fut.await.map_err(|err| {
            warn!(
                "Audio proxy car SETUP failed: reason={} stream_type={} audio_type={} audio_format={} input={} latency_ms={}",
                rtsp_error_category(&err),
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                format_label(pcm_audio_format),
                duplex,
                pcm_latency.as_millis()
            );
            err
        })?; // blocks RTSP thread with a 2s timeout
        player_guard.install_guard(guard).map_err(|err| {
            warn!(
                "Audio proxy open failed: reason=guard_rejected stage=install_guard stream_type={} audio_type={} input={}",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                duplex
            );
            err
        })?;
        if source.retired() {
            warn!(
                "Audio proxy open failed: reason=source_retired stage=after_setup stream_type={} audio_type={} input={}",
                stream_type_label(stream_type),
                audio_type_label(audio_type),
                duplex
            );
            return Err(RtspError::Closed);
        }

        // Car SETUP succeeded; this is now a real negotiated output route,
        // but playback remains "starting" until AudioPlayerEvent::Start.
        if let Some(status) = audio_observer.as_ref() {
            status.configured_target(
                pcm_format.sample_rate,
                pcm_format.channels_per_frame,
                u32::try_from(pcm_latency.as_millis()).unwrap_or(0),
            );
            status.configured_input(duplex);
        }
        info!(
            "Audio proxy car SETUP accepted: stream_type={} audio_type={} audio_format={} input={} latency_ms={} pending_mic={}",
            stream_type_label(stream_type),
            audio_type_label(audio_type),
            format_label(pcm_audio_format),
            duplex,
            pcm_latency.as_millis(),
            if pending_mic.is_some() { "pending" } else { "none" }
        );
        Ok((Box::new(audio_pair.0), pending_mic))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backlog_trim_is_music_only() {
        let trim = Some(BacklogTrim::with_target(Duration::from_millis(150)));
        assert_eq!(music_backlog_trim(StreamType::MainAudio, AudioType::Media, false, trim), trim);
        assert_eq!(music_backlog_trim(StreamType::MainHighAudio, AudioType::Media, false, trim), trim);
        assert_eq!(music_backlog_trim(StreamType::MainAudio, AudioType::Media, false, None), None);
        assert_eq!(music_backlog_trim(StreamType::MainAudio, AudioType::Media, true, trim), None);
        for voice in [AudioType::Telephony, AudioType::SpeechRecognition, AudioType::Alert, AudioType::Default] {
            assert_eq!(music_backlog_trim(StreamType::MainAudio, voice, false, trim), None);
        }
        assert_eq!(music_backlog_trim(StreamType::AltAudio, AudioType::Media, false, trim), None);
    }
}
