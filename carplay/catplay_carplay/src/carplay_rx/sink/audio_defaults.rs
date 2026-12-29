use crate::{
    carplay_rx::sink::AirPlayReceiver,
    msg::{AudioFormat, AudioFormatStruct, AudioLatency, AudioType, InfoMessageResponse, StreamType},
};

impl AirPlayReceiver {
    pub fn setup_audio_defaults(r: &mut InfoMessageResponse) {
        // --- Main Audio - Compatibility ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: Some(AudioFormat::PCM_8000_MONO | AudioFormat::PCM_16000_MONO | AudioFormat::PCM_24000_MONO),
            audio_output_formats: Some(
                AudioFormat::PCM_8000_MONO
                    | AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO
                    | AudioFormat::PCM_44100_STEREO
                    | AudioFormat::PCM_48000_STEREO,
            ),
            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::Compatibility),
        });

        // --- Alt Audio - Compatibility ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: None,
            audio_output_formats: Some(
                AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO
                    | AudioFormat::PCM_44100_STEREO
                    | AudioFormat::PCM_48000_STEREO,
            ),
            stream_type: StreamType::AltAudio,
            audio_type: Some(AudioType::Compatibility),
        });

        // --- Main Audio - Alert ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: None,
            audio_output_formats: Some(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO),
            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::Alert),
        });

        // --- Main Audio - Default ---
        // Advertised masks reflect demonstrated receiver support, not inferred
        // passthrough eligibility. PCM defaults are retained; compressed formats
        // are only advertised where the implemented setup path supports them.
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: Some(AudioFormat::PCM_24000_MONO | AudioFormat::PCM_16000_MONO),
            audio_output_formats: Some(AudioFormat::PCM_24000_MONO | AudioFormat::PCM_16000_MONO),
            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::Default),
        });

        // --- Main Audio - Media ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: None,
            audio_output_formats: Some(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO),
            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::Media),
        });

        // --- Main Audio - Telephony ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: Some(
                AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO
                    | AudioFormat::PCM_32000_MONO,
            ),
            audio_output_formats: Some(
                AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO
                    | AudioFormat::PCM_32000_MONO,
            ),

            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::Telephony),
        });

        // --- Main Audio - SpeechRecognition (Siri) ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: Some(
                AudioFormat::PCM_8000_MONO
                    | AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO,
            ),
            audio_output_formats: Some(
                AudioFormat::PCM_8000_MONO
                    | AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO,
            ),
            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::SpeechRecognition),
        });

        // --- Alt Audio - Default ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: None,
            audio_output_formats: Some(
                AudioFormat::PCM_16000_MONO
                    | AudioFormat::PCM_24000_MONO
                    | AudioFormat::PCM_44100_STEREO
                    | AudioFormat::PCM_48000_STEREO,
            ),
            stream_type: StreamType::AltAudio,
            audio_type: Some(AudioType::Default),
        });

        // --- Main High Audio - Media ---
        r.audio_formats.push(AudioFormatStruct {
            audio_input_formats: None,
            audio_output_formats: Some(AudioFormat::AAC_LC_48000_STEREO | AudioFormat::AAC_LC_44100_STEREO),
            stream_type: StreamType::MainHighAudio,
            audio_type: Some(AudioType::Media),
        });

        // --- Audio Latencies ---
        //
        // Normal CarPlay audio uses arrival-time pacing with a latency buffer
        // (SETUP `audio_latency_ms`, clamped to 32..2000ms; legacy conversion
        // enforces a 250ms floor). Advertise that same floor here so /info does
        // not claim zero-latency buffering that the receiver does not schedule.
        const NOMINAL_AUDIO_SCHEDULING_LATENCY_MICROS: u64 = 250_000;
        let lat = Some(NOMINAL_AUDIO_SCHEDULING_LATENCY_MICROS);

        for (stype, atype, input_latency, output_latency) in [
            // -------- MainAudio --------

            // MainAudio catch-all (duplex)
            (StreamType::MainAudio, None, lat, lat),
            // MainAudio Default (duplex)
            (StreamType::MainAudio, Some(AudioType::Default), lat, lat),
            // MainAudio Media (output-only)
            (StreamType::MainAudio, Some(AudioType::Media), None, lat),
            // MainAudio Telephony (duplex)
            (StreamType::MainAudio, Some(AudioType::Telephony), lat, lat),
            // MainAudio SpeechRecognition (duplex)
            (StreamType::MainAudio, Some(AudioType::SpeechRecognition), lat, lat),
            // MainAudio Alert (output-only)
            (StreamType::MainAudio, Some(AudioType::Alert), None, lat),
            // -------- AltAudio --------

            // AltAudio catch-all (output-only)
            (StreamType::AltAudio, None, None, lat),
            // AltAudio Default (output-only)
            (StreamType::AltAudio, Some(AudioType::Default), None, lat),
            // -------- MainHighAudio --------

            // MainHighAudio Media (output-only)
            (StreamType::MainHighAudio, Some(AudioType::Media), None, lat),
        ] {
            r.audio_latencies.push(AudioLatency {
                stream_type: Some(stype),
                audio_type: atype,
                sr: None,
                ss: None,
                ch: None,
                input_latency_micros: input_latency.map(Into::into),
                output_latency_micros: output_latency.map(Into::into),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::InfoMessageResponse;

    #[test]
    fn info_audio_latencies_match_scheduling_floor() {
        // Normal audio scheduling uses a 250ms latency-buffer floor
        // (legacy conversion enforces it; setup clamps 32..2000ms).
        let mut r = InfoMessageResponse::default();
        AirPlayReceiver::setup_audio_defaults(&mut r);
        assert!(!r.audio_latencies.is_empty(), "audio latencies must be advertised");
        for l in &r.audio_latencies {
            if let Some(v) = l.output_latency_micros {
                assert_eq!(u64::from(v), 250_000, "output latency must match 250ms scheduling floor for {l:?}");
            }
            if let Some(v) = l.input_latency_micros {
                assert_eq!(u64::from(v), 250_000, "input latency must match 250ms scheduling floor for {l:?}");
            }
        }
    }

    #[test]
    fn advertised_audio_formats_match_demonstrated_receiver_support() {
        // Issue #956: Opus masks were advertised but not evidenced as permitted by
        // the CarPlay setup path CatPlay implements (backend_eval::evidenced_setup_path_permitted
        // rejects Opus). That table is offline setup/advertisement evidence only; it is
        // not the runtime SETUP acceptance gate and not the passthrough gate. Masks
        // describe demonstrated receiver support, not inferred passthrough eligibility.
        // Keep PCM defaults; do not advertise Opus.
        let mut r = InfoMessageResponse::default();
        AirPlayReceiver::setup_audio_defaults(&mut r);

        let aac_lc = AudioFormat::AAC_LC_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO;
        let aac_eld = AudioFormat::AAC_ELD_44100_STEREO
            | AudioFormat::AAC_ELD_48000_STEREO
            | AudioFormat::AAC_ELD_44100_MONO
            | AudioFormat::AAC_ELD_48000_MONO
            | AudioFormat::AAC_ELD_16000_MONO
            | AudioFormat::AAC_ELD_24000_MONO;
        let alac = AudioFormat::ALAC_44100_16_STEREO
            | AudioFormat::ALAC_44100_24_STEREO
            | AudioFormat::ALAC_48000_16_STEREO
            | AudioFormat::ALAC_48000_24_STEREO;
        let opus = AudioFormat::OPUS_16000_MONO | AudioFormat::OPUS_24000_MONO | AudioFormat::OPUS_48000_MONO;
        for f in &r.audio_formats {
            let in_mask = f.audio_input_formats.unwrap_or(AudioFormat::empty());
            let out_mask = f.audio_output_formats.unwrap_or(AudioFormat::empty());
            for (label, mask) in [("AAC-ELD", aac_eld), ("ALAC", alac), ("Opus", opus)] {
                assert!(
                    (in_mask & mask).is_empty(),
                    "input mask must not advertise {label} for {:?}/{:?}: {:?}",
                    f.stream_type,
                    f.audio_type,
                    in_mask
                );
                assert!(
                    (out_mask & mask).is_empty(),
                    "output mask must not advertise {label} for {:?}/{:?}: {:?}",
                    f.stream_type,
                    f.audio_type,
                    out_mask
                );
            }
            if f.stream_type != StreamType::MainHighAudio {
                assert!(
                    ((in_mask | out_mask) & aac_lc).is_empty(),
                    "AAC-LC must only be advertised on MainHighAudio for {:?}/{:?}",
                    f.stream_type,
                    f.audio_type
                );
            }
        }

        // MainHighAudio/Media is the only compressed advertisement: exactly AAC-LC
        // stereo at 44.1/48 kHz, output-only. This is the advertised mask, not proof
        // that a phone selects it or that the car accepts compressed TX.
        let main_high: Vec<_> = r.audio_formats.iter().filter(|f| f.stream_type == StreamType::MainHighAudio).collect();
        assert_eq!(main_high.len(), 1);
        assert_eq!(main_high[0].audio_type, Some(AudioType::Media));
        assert_eq!(main_high[0].audio_input_formats, None);
        assert_eq!(main_high[0].audio_output_formats, Some(aac_lc));

        // PCM defaults remain advertised for the primary media/default paths.
        let has_main_media_pcm = r.audio_formats.iter().any(|f| {
            f.stream_type == StreamType::MainAudio
                && f.audio_type == Some(AudioType::Media)
                && f.audio_output_formats
                    .is_some_and(|m| m.contains(AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO))
        });
        assert!(has_main_media_pcm, "MainAudio/Media PCM default output must remain advertised");

        let has_main_default_pcm = r.audio_formats.iter().any(|f| {
            f.stream_type == StreamType::MainAudio
                && f.audio_type == Some(AudioType::Default)
                && f.audio_input_formats.is_some_and(|m| m.contains(AudioFormat::PCM_24000_MONO | AudioFormat::PCM_16000_MONO))
                && f.audio_output_formats.is_some_and(|m| m.contains(AudioFormat::PCM_24000_MONO | AudioFormat::PCM_16000_MONO))
        });
        assert!(has_main_default_pcm, "MainAudio/Default PCM must remain advertised");

        let speech_pcm = AudioFormat::PCM_8000_MONO | AudioFormat::PCM_16000_MONO | AudioFormat::PCM_24000_MONO;
        let has_speech_pcm = r.audio_formats.iter().any(|f| {
            f.stream_type == StreamType::MainAudio
                && f.audio_type == Some(AudioType::SpeechRecognition)
                && f.audio_input_formats.is_some_and(|m| m.contains(speech_pcm))
                && f.audio_output_formats.is_some_and(|m| m.contains(speech_pcm))
        });
        assert!(has_speech_pcm, "MainAudio/SpeechRecognition must advertise 8/16/24 kHz mono PCM");

        let alt_pcm = AudioFormat::PCM_16000_MONO | AudioFormat::PCM_24000_MONO | AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO;
        for audio_type in [AudioType::Compatibility, AudioType::Default] {
            let has_alt = r.audio_formats.iter().any(|f| {
                f.stream_type == StreamType::AltAudio
                    && f.audio_type == Some(audio_type)
                    && f.audio_output_formats.is_some_and(|m| m.contains(alt_pcm))
            });
            assert!(has_alt, "AltAudio/{audio_type:?} must advertise 16/24 kHz mono and 44.1/48 kHz stereo PCM");
        }
    }
}
