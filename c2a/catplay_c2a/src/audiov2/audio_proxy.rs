use std::time::Duration;

use catplay_carplay::{
    audio::{AudioPlayerBox, AudioRecorderBox, AudioStreamBasicDescription},
    carplay_tx::{AirPlayTransmitter, AirPlayTransmitterProxyRef},
    msg::{AudioFormat, AudioType, StreamType},
    rtsp_frame::{RtspError, RtspResult},
};
use log::{debug, error};

use crate::{proxy::pcm_proxy::PcmProxyPlayer, proxy_rpc::PhoneSession};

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
        source: &PhoneSession,
    ) -> RtspResult<(AudioPlayerBox<i16>, Option<AudioRecorderBox<i16>>)> {
        debug!(
            "Starting stream {stream_type:?} with {audio_format:?}; mapped pcm is {:?}",
            AudioFormat::try_from(pcm_format)
        );
        let audio_format = AudioFormat::try_from(pcm_format).map_err(|_| RtspError::Unknown)?;

        // Open a proxy audio stream towards the car

        // The serialized car task must finish any released previous stream
        // before reusing its downstream stream type.
        car.drain_teardown_queue().await?;
        if source.retired() { return Err(RtspError::Closed); }
        let audio_pair = PcmProxyPlayer::pair_with_audio(audio_observer.clone());
        let player_guard = audio_pair.0.revocation();
        source.register_audio(player_guard.clone())?;
        let mut mic_player = None;
        let mut pending_mic = None;

        if duplex {
            // If audio type is Telephony or SpeechRecognition, open a duplex stream with a microphone too
            // in such case, `open_microphone` will follow `open_audio` (that order is a small implementation detail)
            // and we will have an instance of AudioRecorder to return as a microphone proxy
            let p = PcmProxyPlayer::pair();
            source.register_audio(p.0.revocation())?;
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

        let guard_fut = car.setup_audio(
            pcm_latency,
            stream_type,
            audio_format,
            audio_type,
            mic_player,
            Box::new(audio_pair.1),
        );

        let guard = guard_fut
            .await // blocks RTSP thread with a 2s timeout
            .inspect_err(|err| error!("Failed to setup audio transmitter? {err}"))?;
        player_guard.install_guard(guard)?;
        if source.retired() { return Err(RtspError::Closed); }

        // Car SETUP succeeded; this is now a real negotiated output route,
        // but playback remains "starting" until AudioPlayerEvent::Start.
        if let Some(status) = audio_observer.as_ref() {
            status.configured(pcm_format.sample_rate, pcm_format.channels_per_frame);
        }
        Ok((Box::new(audio_pair.0), pending_mic))
    }
}
