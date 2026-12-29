use catplay_carplay::{
    audio::AudioStreamBasicDescription,
    msg::{AudioFormat, AudioFormatStruct, AudioType, StreamType},
};

fn car_formats_for(
    car: &[AudioFormatStruct],
    stream_type: StreamType,
    entry_audio_type: Option<AudioType>,
    extract: impl Fn(&AudioFormatStruct) -> Option<AudioFormat>,
) -> Option<AudioFormat> {
    // Prefer the specific audio type, then legacy catch-all capabilities,
    // then Compatibility when the car does not advertise that audio type.
    let audio_type = [entry_audio_type, None, Some(AudioType::Compatibility)]
        .into_iter()
        .find(|audio_type| {
            car.iter().any(|other| {
                other.stream_type == stream_type
                    && other.audio_type == *audio_type
                    && extract(other).is_some()
            })
        })?;
    car.iter()
        .filter(|other| other.stream_type == stream_type && other.audio_type == audio_type)
        .filter_map(extract)
        .reduce(|formats, other| formats | other)
}

fn required_car_pcm(format: AudioFormat) -> Option<AudioFormat> {
    let asbd = AudioStreamBasicDescription::try_from(format).ok()?;
    let bits = if asbd.format.is_pcm() {
        asbd.bits_per_channel
    } else {
        16
    };
    let pcm = match (asbd.sample_rate, asbd.channels_per_frame, bits) {
        (8_000, 1, 16) => AudioFormat::PCM_8000_MONO,
        (8_000, 2, 16) => AudioFormat::PCM_8000_STEREO,
        (16_000, 1, 16) => AudioFormat::PCM_16000_MONO,
        (16_000, 2, 16) => AudioFormat::PCM_16000_STEREO,
        (24_000, 1, 16) => AudioFormat::PCM_24000_MONO,
        (24_000, 2, 16) => AudioFormat::PCM_24000_STEREO,
        (32_000, 1, 16) => AudioFormat::PCM_32000_MONO,
        (32_000, 2, 16) => AudioFormat::PCM_32000_STEREO,
        (44_100, 1, 16) => AudioFormat::PCM_44100_MONO,
        (44_100, 2, 16) => AudioFormat::PCM_44100_STEREO,
        (44_100, 1, 24) => AudioFormat::PCM_44100_24_MONO,
        (44_100, 2, 24) => AudioFormat::PCM_44100_24_STEREO,
        (48_000, 1, 16) => AudioFormat::PCM_48000_MONO,
        (48_000, 2, 16) => AudioFormat::PCM_48000_STEREO,
        (48_000, 1, 24) => AudioFormat::PCM_48000_24_MONO,
        (48_000, 2, 24) => AudioFormat::PCM_48000_24_STEREO,
        _ => return None,
    };
    Some(pcm)
}

/// Preferred 16-bit PCM fallback layouts for a car that does not expose a
/// default rate/channel for a stream. All are pass-through i16 PCM formats
/// supported by the existing decoder/proxy path.
const FALLBACK_PCM: [AudioFormat; 12] = [
    AudioFormat::PCM_48000_STEREO,
    AudioFormat::PCM_44100_STEREO,
    AudioFormat::PCM_48000_MONO,
    AudioFormat::PCM_44100_MONO,
    AudioFormat::PCM_32000_MONO,
    AudioFormat::PCM_32000_STEREO,
    AudioFormat::PCM_24000_MONO,
    AudioFormat::PCM_24000_STEREO,
    AudioFormat::PCM_16000_MONO,
    AudioFormat::PCM_16000_STEREO,
    AudioFormat::PCM_8000_MONO,
    AudioFormat::PCM_8000_STEREO,
];

fn preferred_car_pcm(pcm: AudioFormat) -> Option<AudioFormat> {
    FALLBACK_PCM.into_iter().find(|candidate| pcm.intersects(*candidate))
}

fn filter_formats_by_pcm(formats: &mut AudioFormat, pcm: AudioFormat) {
    for format in *formats {
        let Some(required) = required_car_pcm(format) else {
            // No conversion path exists for an unknown format; never leak it
            // through as if the car had advertised support.
            formats.remove(format);
            continue;
        };
        // No resampling, remixing or bit-depth conversion: the car must
        // advertise the exact PCM rate/channel/bit layout it will receive.
        if !pcm.intersects(required) {
            formats.remove(format);
        }
    }
}

fn filter_or_fallback(formats: &mut AudioFormat, pcm: AudioFormat, allow_fallback: bool) {
    let had_formats = !formats.is_empty();
    filter_formats_by_pcm(formats, pcm);
    if allow_fallback && had_formats && formats.is_empty() {
        if let Some(fallback) = preferred_car_pcm(pcm) {
            *formats = fallback;
        }
    }
}

/// The proxy decodes to PCM without resampling or remixing. Advertise formats
/// only where the car can consume (output) or produce (input) the exact PCM
/// rate/channel layout, including for compressed input formats. When the
/// head unit exposes a supported PCM layout but none of our call/default
/// masks match it, fall back to that exact layout so iPhone can still select
/// a playable stream (e.g. telephony at 48 kHz stereo on a 48k-only car).
pub(super) fn filter_audio_sample_rates(iphone: &mut [AudioFormatStruct], car: &[AudioFormatStruct]) {
    for entry in iphone {
        // AudioProxyUtil opens MainHighAudio on the car as MainAudio.
        let stream_type = match entry.stream_type {
            StreamType::MainHighAudio => StreamType::MainAudio,
            stream_type => stream_type,
        };
        let allow_fallback = entry.stream_type != StreamType::MainHighAudio;

        let out_pcm = car_formats_for(car, stream_type, entry.audio_type, |other| other.audio_output_formats);
        if let Some(formats) = entry.audio_output_formats.as_mut() {
            filter_or_fallback(formats, out_pcm.unwrap_or(AudioFormat::empty()), allow_fallback);
        }

        // Older/compatibility head units sometimes omit audio_input_formats.
        // Keep legacy input advertisement when the car gave no capability at
        // all, but when it exposes output formats mirror those for a coherent
        // duplex format instead of leaving an incompatible input-only mask.
        let in_pcm = car_formats_for(car, stream_type, entry.audio_type, |other| other.audio_input_formats)
            .or(out_pcm);
        if let (Some(formats), Some(in_pcm)) = (entry.audio_input_formats.as_mut(), in_pcm) {
            filter_or_fallback(formats, in_pcm, allow_fallback);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::{carplay_rx::sink::AirPlayReceiver, msg::InfoMessageResponse};
    use insta::assert_debug_snapshot;

    fn defaults() -> Vec<AudioFormatStruct> {
        let mut info = InfoMessageResponse::default();
        AirPlayReceiver::setup_audio_defaults(&mut info);
        info.audio_formats
    }

    fn car_format(stream_type: StreamType, audio_type: Option<AudioType>, formats: AudioFormat) -> AudioFormatStruct {
        AudioFormatStruct {
            stream_type,
            audio_type,
            audio_input_formats: None,
            audio_output_formats: Some(formats),
        }
    }

    fn input(info: &[AudioFormatStruct], stream_type: StreamType, audio_type: AudioType) -> AudioFormat {
        info.iter()
            .find(|entry| entry.stream_type == stream_type && entry.audio_type == Some(audio_type))
            .unwrap()
            .audio_input_formats
            .unwrap()
    }

    fn output(info: &[AudioFormatStruct], stream_type: StreamType, audio_type: AudioType) -> AudioFormat {
        info.iter()
            .find(|entry| entry.stream_type == stream_type && entry.audio_type == Some(audio_type))
            .unwrap()
            .audio_output_formats
            .unwrap()
    }

    #[test]
    fn defaults_follow_single_car_pcm_rate_including_aac_and_opus() {
        for (pcm, aac, rejected_rate) in [
            (AudioFormat::PCM_44100_STEREO, AudioFormat::AAC_LC_44100_STEREO, 48_000),
            (AudioFormat::PCM_48000_STEREO, AudioFormat::AAC_LC_48000_STEREO, 44_100),
        ] {
            let mut info = defaults();
            let original = info.clone();
            let car = [
                car_format(StreamType::MainAudio, None, pcm),
                car_format(StreamType::AltAudio, None, pcm),
            ];
            filter_audio_sample_rates(&mut info, &car);
            assert_eq!(output(&info, StreamType::MainHighAudio, AudioType::Media), aac);
            assert_eq!(output(&info, StreamType::MainAudio, AudioType::Media), pcm);
            for (entry, original) in info.iter().zip(&original) {
                assert_eq!(entry.audio_input_formats.is_some(), original.audio_input_formats.is_some());
                if let Some(input) = entry.audio_input_formats {
                    assert_eq!(input, pcm, "duplex input must use the car-supported layout");
                }
                for format in entry.audio_output_formats.unwrap() {
                    assert_ne!(
                        AudioStreamBasicDescription::try_from(format)
                            .unwrap()
                            .sample_rate,
                        rejected_rate
                    );
                }
            }
            // The car supports one PCM layout: unmatching call/default masks
            // fall back to that exact layout instead of advertising 0x0.
            assert_eq!(
                output(&info, StreamType::MainAudio, AudioType::Telephony),
                pcm
            );
            assert_eq!(
                input(&info, StreamType::MainAudio, AudioType::Telephony),
                pcm
            );
            assert_eq!(
                output(&info, StreamType::MainAudio, AudioType::SpeechRecognition),
                pcm
            );
            assert_eq!(
                input(&info, StreamType::MainAudio, AudioType::SpeechRecognition),
                pcm
            );
        }
    }

    #[test]
    fn both_media_rates_preserve_defaults_except_unsupported_16k_and_24k() {
        let mut info = defaults();
        let original = info.clone();
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO,
            ),
            car_format(
                StreamType::AltAudio,
                None,
                AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO,
            ),
        ];
        filter_audio_sample_rates(&mut info, &car);
        // Supporting both media rates does not imply support for 8/16/24/32 kHz
        // microphone/voice output. Entries that lose every offered layout fall
        // back to the preferred supported car layout (48 kHz stereo), and an
        // omitted car input mask mirrors the output mask for coherent duplex.
        let unsupported = AudioFormat::PCM_8000_MONO
            | AudioFormat::PCM_16000_MONO
            | AudioFormat::PCM_24000_MONO
            | AudioFormat::PCM_32000_MONO;
        let supported = AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO;
        for (entry, original) in info.iter().zip(original) {
            let expected_output = original.audio_output_formats.map(|formats| {
                let filtered = formats - unsupported;
                if filtered.is_empty() { AudioFormat::PCM_48000_STEREO } else { filtered }
            });
            assert_eq!(entry.audio_output_formats, expected_output);
            assert_eq!(
                entry.audio_input_formats,
                original.audio_input_formats.map(|formats| {
                    let filtered = formats - unsupported;
                    if filtered.is_empty() { AudioFormat::PCM_48000_STEREO } else { filtered }
                })
            );
            assert!(entry.audio_output_formats.unwrap_or(AudioFormat::empty()).intersects(supported) ||
                entry.stream_type == StreamType::MainHighAudio);
            assert!(entry.audio_input_formats.unwrap_or(AudioFormat::empty()) - supported == AudioFormat::empty());
        }
    }

    #[test]
    fn stereo_48k_only_car_gets_playable_call_and_output_fallback() {
        let car = [
            car_format(StreamType::MainAudio, None, AudioFormat::PCM_48000_STEREO),
            car_format(StreamType::AltAudio, None, AudioFormat::PCM_48000_STEREO),
        ];
        let mut info = defaults();
        filter_audio_sample_rates(&mut info, &car);
        for audio_type in [AudioType::Telephony, AudioType::SpeechRecognition, AudioType::Default] {
            assert_eq!(output(&info, StreamType::MainAudio, audio_type), AudioFormat::PCM_48000_STEREO);
            assert_eq!(input(&info, StreamType::MainAudio, audio_type), AudioFormat::PCM_48000_STEREO);
        }
        assert_eq!(output(&info, StreamType::MainAudio, AudioType::Media), AudioFormat::PCM_48000_STEREO);
        assert_eq!(output(&info, StreamType::AltAudio, AudioType::Default), AudioFormat::PCM_48000_STEREO);
        assert_eq!(output(&info, StreamType::AltAudio, AudioType::Compatibility), AudioFormat::PCM_48000_STEREO);
        assert_eq!(output(&info, StreamType::MainHighAudio, AudioType::Media), AudioFormat::AAC_LC_48000_STEREO);
        for entry in &info {
            if let Some(out) = entry.audio_output_formats {
                assert!(!out.is_empty(), "output mask must stay playable for {:?}/{:?}", entry.stream_type, entry.audio_type);
            }
        }
    }

    #[test]
    fn stream_and_audio_type_capabilities_are_kept_separate() {
        let mut info = defaults();
        let car = [
            car_format(StreamType::MainAudio, Some(AudioType::Compatibility), AudioFormat::PCM_44100_STEREO),
            car_format(StreamType::MainAudio, Some(AudioType::Media), AudioFormat::PCM_48000_STEREO),
            car_format(StreamType::AltAudio, None, AudioFormat::PCM_44100_STEREO),
        ];
        filter_audio_sample_rates(&mut info, &car);
        assert_eq!(
            output(&info, StreamType::MainHighAudio, AudioType::Media),
            AudioFormat::AAC_LC_48000_STEREO
        );
        assert_eq!(
            output(&info, StreamType::MainAudio, AudioType::Alert),
            AudioFormat::PCM_44100_STEREO
        );
        assert_eq!(
            output(&info, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_44100_STEREO
        );
    }

    #[test]
    fn mhi2q_210_81_uses_48k_for_media_and_16k_for_alt_audio() {
        // HARMAN / AUDI 4940, sourceVersion "210.81".
        let car = [
            AudioFormatStruct {
                audio_input_formats: Some(AudioFormat::PCM_16000_MONO),
                audio_output_formats: Some(AudioFormat::PCM_16000_MONO | AudioFormat::PCM_48000_STEREO),
                stream_type: StreamType::MainAudio,
                audio_type: None,
            },
            AudioFormatStruct {
                audio_input_formats: Some(AudioFormat::PCM_16000_MONO),
                audio_output_formats: Some(AudioFormat::PCM_16000_MONO),
                stream_type: StreamType::AltAudio,
                audio_type: None,
            },
        ];

        let mut iphone = defaults();
        filter_audio_sample_rates(&mut iphone, &car);

        // Wireless media must decode to the car's PCM 48 kHz stereo.
        assert_eq!(
            output(&iphone, StreamType::MainHighAudio, AudioType::Media),
            AudioFormat::AAC_LC_48000_STEREO,
        );

        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Media),
            AudioFormat::PCM_48000_STEREO,
        );

        // The legacy PCM-only entry must remain usable at 16 kHz.
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Compatibility),
            AudioFormat::PCM_16000_MONO,
        );

        // Advertised defaults carry no Opus (#956), and 16 kHz PCM survives
        // for both AltAudio/Default (turn-by-turn nav) and SpeechRecognition (Siri).
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_16000_MONO,
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            AudioFormat::PCM_16000_MONO,
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            AudioFormat::PCM_16000_MONO,
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Default),
            AudioFormat::PCM_16000_MONO,
        );

        let opus = AudioFormat::OPUS_16000_MONO | AudioFormat::OPUS_24000_MONO | AudioFormat::OPUS_48000_MONO;
        for entry in &iphone {
            let input = entry.audio_input_formats.unwrap_or(AudioFormat::empty());
            let output = entry.audio_output_formats.unwrap_or(AudioFormat::empty());
            assert!((input & opus).is_empty(), "no Opus input for {:?}/{:?}", entry.stream_type, entry.audio_type);
            assert!((output & opus).is_empty(), "no Opus output for {:?}/{:?}", entry.stream_type, entry.audio_type);
            if let Some(in_mask) = entry.audio_input_formats {
                assert!(!in_mask.is_empty(), "audio_input_formats must not collapse to 0x0 for {:?}/{:?}", entry.stream_type, entry.audio_type);
            }
            if let Some(out_mask) = entry.audio_output_formats {
                assert!(!out_mask.is_empty(), "audio_output_formats must not collapse to 0x0 for {:?}/{:?}", entry.stream_type, entry.audio_type);
            }
        }
        assert_debug_snapshot!(iphone);
    }

    #[test]
    fn input_formats_are_filtered_symmetrically_against_car_input_rates() {
        let car = [
            AudioFormatStruct {
                audio_input_formats: Some(AudioFormat::PCM_8000_MONO),
                audio_output_formats: Some(AudioFormat::PCM_24000_MONO | AudioFormat::PCM_48000_STEREO),
                stream_type: StreamType::MainAudio,
                audio_type: None,
            },
            AudioFormatStruct {
                audio_input_formats: None,
                audio_output_formats: Some(AudioFormat::PCM_24000_MONO),
                stream_type: StreamType::AltAudio,
                audio_type: None,
            },
        ];

        let mut iphone = defaults();
        filter_audio_sample_rates(&mut iphone, &car);

        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            AudioFormat::PCM_8000_MONO,
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::SpeechRecognition),
            AudioFormat::PCM_24000_MONO,
        );
        assert_eq!(
            input(&iphone, StreamType::MainAudio, AudioType::Compatibility),
            AudioFormat::PCM_8000_MONO,
        );
        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Compatibility),
            AudioFormat::PCM_24000_MONO | AudioFormat::PCM_48000_STEREO,
        );
        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_24000_MONO,
        );
    }
}
