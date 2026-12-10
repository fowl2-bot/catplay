//! Offline synthetic stability and performance preset measurement harness
//! for `catplay_desktop_receiver`. Uses synthetic OpenH264 frames, deterministic
//! PCM rings, and local AirPlay trait mocks; no radio, Wi-Fi, Bluetooth, or
//! hardware I/O.

use bytes::BytesMut;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverSink,
    modes::{AirPlayModeState, EntityEnum, ResourceState},
    msg::{AudioFormat, AudioType, StreamType},
    rtsp_frame::RtspError,
    screen::rx::ScreenReceiverSink,
    video::{EncodedVideoFrame, Pts},
};
use catplay_desktop::{
    PresentationSource,
    audio::{AudioConverter, AudioSpec},
    pacing_diagnostics::Pacing,
    settings::{DesktopSettings, PerformancePreset, VIDEO_QUEUE_BYTES_HIGH, VIDEO_QUEUE_BYTES_STANDARD},
    software::{H264Decoder, HEIGHT as SYNTH_HEIGHT, SyntheticEncoder, WIDTH as SYNTH_WIDTH},
};
use catplay_hid::{TouchScreenMultiReport, TouchScreenSingleReport};
use futures::executor::block_on;
use std::time::{Duration, Instant};


mod support;
use support::{Harness, split_annex_b_for_airplay};

fn default_sps_pps() -> Vec<u8> {
    vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 0, 1, 0x68, 0xce]
}

fn make_encoded_frame(
    width: u32,
    height: u32,
    nal: u8,
    payload_len: usize,
    pts: Instant,
) -> EncodedVideoFrame {
    let total = payload_len.max(6);
    let mut data = BytesMut::with_capacity(total);
    data.extend_from_slice(&[0, 0, 0, 1, nal]);
    data.resize(total, 0x80);
    EncodedVideoFrame {
        pts: Pts(pts),
        width,
        height,
        data,
        config: None,
        nal_offsets: None,
        is_keyframe: None,
        header_buf: BytesMut::new(),
        chacha_tag_buf: BytesMut::new(),
    }
}

fn fill_sine_pcm(buf: &mut [i16], phase: &mut usize, channels: usize, freq_div: usize) {
    for frame in buf.chunks_exact_mut(channels) {
        let sample = if (*phase / freq_div) % 2 == 0 { 9000 } else { -9000 };
        for ch in frame {
            *ch = sample;
        }
        *phase = phase.wrapping_add(1);
    }
}

#[test]
fn preset_profiles_measure_real_queue_and_negotiation_tradeoffs() {
    for preset in PerformancePreset::ALL {
        let mut settings = DesktopSettings::default();
        preset.apply(&mut settings);
        let max_frames = settings.effective_video_queue_frames();
        let max_bytes = settings.video_queue_bytes();

        let mut h = Harness::from_settings(&settings);
        let info = h.advertise_info();
        let disp = info.displays.last().unwrap();
        let neg = settings.negotiated_display();
        assert_eq!(disp.width_pixels, u32::from(neg.width));
        assert_eq!(disp.height_pixels, u32::from(neg.height));
        assert_eq!(disp.max_fps, Some(u32::from(neg.fps)));
        assert_eq!(h.desktop.video_queue_limits(), (max_frames, max_bytes));

        let single_desc = TouchScreenSingleReport::descriptor(neg.width, neg.height);
        let multi_desc = TouchScreenMultiReport::descriptor(neg.width, neg.height);
        assert!(info.hid_devices.iter().any(|d| {
            d.hid_descriptor.as_ref() == &single_desc || d.hid_descriptor.as_ref() == &multi_desc
        }));

        let mut screen = h.open_screen(disp.width_pixels, disp.height_pixels, default_sps_pps());
        let _ = h.drain_rtsp_count();

        // Feed a 10-frame burst without popping to observe exact overflow threshold.
        for i in 0..10u64 {
            let nal = if i == 0 { 0x65 } else { 0x41 };
            let pts = Instant::now();
            block_on(screen.process_frame(make_encoded_frame(
                disp.width_pixels,
                disp.height_pixels,
                nal,
                256,
                pts,
            )))
            .unwrap();
        }
        let diag = h.desktop.diagnostics().unwrap();
        let keyframe_requests = h.drain_rtsp_count();
        match preset {
            PerformancePreset::LowLatency => {
                assert_eq!(max_frames, 4);
                assert_eq!(max_bytes, VIDEO_QUEUE_BYTES_STANDARD);
                assert_eq!(diag.video_overflows, 1);
                assert!(keyframe_requests >= 1);
            }
            PerformancePreset::Balanced => {
                assert_eq!(max_frames, 8);
                assert_eq!(max_bytes, VIDEO_QUEUE_BYTES_STANDARD);
                assert_eq!(diag.video_overflows, 1);
                assert!(keyframe_requests >= 1);
            }
            PerformancePreset::HighQuality => {
                assert_eq!(max_frames, 12);
                assert_eq!(max_bytes, VIDEO_QUEUE_BYTES_HIGH);
                assert_eq!(diag.video_overflows, 0);
                assert_eq!(diag.video_queue_depth, 10);
            }
        }

        // Verify byte cap difference directly: 2.5 MiB access unit succeeds only on HighQuality.
        let big_res = block_on(screen.process_frame(make_encoded_frame(
            disp.width_pixels,
            disp.height_pixels,
            0x65,
            2_500_000,
            Instant::now(),
        )));
        if preset == PerformancePreset::HighQuality {
            assert!(big_res.is_ok());
        } else {
            assert!(matches!(big_res, Err(RtspError::NotSupported)));
        }

        // Verify switching to LowLatency live triggers reconnect-required and shrinks queue bounds.
        let mut low = DesktopSettings::default();
        PerformancePreset::LowLatency.apply(&mut low);
        let reconnect_needed = h.desktop.apply_desktop_settings(&low);
        assert_eq!(reconnect_needed, preset != PerformancePreset::LowLatency);
        assert_eq!(
            h.desktop.video_queue_limits(),
            (4, VIDEO_QUEUE_BYTES_STANDARD)
        );
        // The connected sender remains under its original negotiated limit until
        // its screen closes; an AU between the old and new caps must not end RTSP.
        if preset == PerformancePreset::HighQuality {
            let between_caps = block_on(screen.process_frame(make_encoded_frame(
                disp.width_pixels,
                disp.height_pixels,
                0x65,
                VIDEO_QUEUE_BYTES_STANDARD + 1,
                Instant::now(),
            )));
            assert!(between_caps.is_ok());
        }
        eprintln!(
            "STABILITY_METRIC_JSON {{\"test\":\"preset_tradeoffs\",\"preset\":\"{}\",\"negotiated\":\"{}x{}@{}\",\"max_frames\":{},\"max_bytes\":{},\"overflows_on_10f_burst\":{},\"final_depth\":{},\"keyframe_requests\":{},\"accepts_2_5mib_au\":{}}}",
            preset.label(),
            neg.width,
            neg.height,
            neg.fps,
            max_frames,
            max_bytes,
            diag.video_overflows,
            diag.video_queue_depth,
            keyframe_requests,
            big_res.is_ok()
        );
    }
}

#[test]
fn synthetic_h264_and_pcm_playback_pipeline_measures_decode_and_queue_latency() {
    let mut settings = DesktopSettings::default();
    PerformancePreset::Balanced.apply(&mut settings);
    let mut h = Harness::from_settings(&settings);
    let _info = h.advertise_info();

    let mut encoder = SyntheticEncoder::new().unwrap();
    let mut decoder = H264Decoder::new().unwrap();

    // Prime one keyframe to extract real OpenH264 SPS/PPS for AirPlay AvccConfigExtended.
    encoder.request_keyframe();
    let first_packet = encoder.next_packet(1, 1).unwrap().unwrap();
    let (sps_pps, first_slice, first_key) = split_annex_b_for_airplay(&first_packet.annex_b);
    assert!(first_key && !sps_pps.is_empty() && !first_slice.is_empty());

    let mut screen = h.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, sps_pps);
    let (_main_player, mut main_prod) = h.open_started_audio(
        StreamType::MainAudio,
        AudioType::Media,
        AudioFormat::PCM_44100_STEREO,
        44_100,
        2,
        16_384,
    );
    let (_alt_player, mut alt_prod) = h.open_started_audio(
        StreamType::AltAudio,
        AudioType::Default,
        AudioFormat::PCM_16000_MONO,
        16_000,
        1,
        8_192,
    );
    let mut modes = AirPlayModeState::default();
    modes.turn_by_turn = EntityEnum::Controller;
    block_on(h.receiver.on_modes(&modes));

    let (audio_id, audio_fmt) = h.desktop.audio_format().unwrap();
    assert_eq!((audio_fmt.sample_rate, audio_fmt.channels_per_frame), (48_000, 2));

    let mut decoded_frames = 0u64;
    let mut decode_sum_us = 0u128;
    let mut decode_max_us = 0u128;
    let mut main_phase = 0usize;
    let mut alt_phase = 0usize;
    let mut non_zero_audio_chunks = 0u64;
    let mut scratch_main = vec![0i16; 2048];
    let mut scratch_alt = vec![0i16; 512];
    let mut pcm_out = vec![0i16; 512 * 2];

    for step in 0..120u64 {
        let slice_bytes = if step == 0 {
            first_slice.clone()
        } else {
            let pkt = encoder.next_packet(1, 1).unwrap().unwrap();
            let (_sp, slice, _k) = split_annex_b_for_airplay(&pkt.annex_b);
            slice
        };
        let encoded = EncodedVideoFrame {
            pts: Pts(Instant::now()),
            width: SYNTH_WIDTH as u32,
            height: SYNTH_HEIGHT as u32,
            data: BytesMut::from(slice_bytes.as_slice()),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        };
        block_on(screen.process_frame(encoded)).unwrap();

        let (_deadline, queued_frame) = h.desktop.pop_video().unwrap();
        assert!(h.desktop.is_current(queued_frame.generation));
        let t0 = Instant::now();
        let decoded = decoder.decode(&queued_frame).unwrap();
        let dt_us = t0.elapsed().as_micros();
        decode_sum_us += dt_us;
        decode_max_us = decode_max_us.max(dt_us);
        if let Some(frame) = decoded {
            assert_eq!((frame.width, frame.height), (SYNTH_WIDTH, SYNTH_HEIGHT));
            assert!(frame.pixels.iter().any(|&p| p != 0));
            decoded_frames += 1;
        }

        if main_prod.capacity() - main_prod.stat().readable >= scratch_main.len() {
            fill_sine_pcm(&mut scratch_main, &mut main_phase, 2, 16);
            main_prod.write(&scratch_main);
        }
        // Inject 4 intermittent nav prompt bursts.
        if (step / 15) % 2 == 0 && alt_prod.capacity() - alt_prod.stat().readable >= scratch_alt.len() {
            fill_sine_pcm(&mut scratch_alt, &mut alt_phase, 1, 8);
            alt_prod.write(&scratch_alt);
        }
        let epoch = h.desktop.audio_epoch(audio_id);
        assert!(PresentationSource::read_pcm_epoch(
            &h.desktop,
            audio_id,
            epoch,
            &mut pcm_out
        ));
        if pcm_out.iter().any(|&s| s != 0) {
            non_zero_audio_chunks += 1;
        }
    }

    let telemetry = h.desktop.telemetry();
    let diag = h.desktop.diagnostics().unwrap();
    let decode_mean_ms = (decode_sum_us as f64 / 120.0) / 1000.0;
    let decode_max_ms = (decode_max_us as f64) / 1000.0;
    let queue_res_mean_ms =
        (diag.video_queue_residence_us as f64 / diag.video_queue_popped.max(1) as f64) / 1000.0;
    let queue_res_max_ms = (diag.video_queue_residence_max_us as f64) / 1000.0;

    assert!(decoded_frames >= 115, "decoded_frames={decoded_frames}");
    assert_eq!(telemetry.codec_errors, 0);
    assert_eq!(telemetry.queue.overflows, 0);
    assert_eq!(telemetry.invalid_timestamps, 0);
    assert_eq!(telemetry.main_pcm_short_frames, 0);
    assert_eq!(non_zero_audio_chunks, 120);
    assert!(decode_mean_ms < 50.0, "decode_mean_ms={decode_mean_ms}");

    eprintln!(
        "STABILITY_METRIC_JSON {{\"test\":\"synthetic_pipeline\",\"decoded_frames\":{},\"decode_mean_ms\":{:.3},\"decode_max_ms\":{:.3},\"queue_res_mean_ms\":{:.3},\"queue_res_max_ms\":{:.3},\"overflows\":{},\"codec_errors\":{},\"invalid_timestamps\":{},\"main_pcm_short_frames\":{},\"audio_chunks\":{}}}",
        decoded_frames,
        decode_mean_ms,
        decode_max_ms,
        queue_res_mean_ms,
        queue_res_max_ms,
        telemetry.queue.overflows,
        telemetry.codec_errors,
        telemetry.invalid_timestamps,
        telemetry.main_pcm_short_frames,
        non_zero_audio_chunks
    );
}

#[test]
fn reconnect_and_fault_injection_storm_preserves_invariants() {
    let mut prev_gen = 0u64;
    let mut prev_epoch = 0u64;
    let mut recovered_cycles = 0u64;
    let mut total_corrupt_rejections = 0u64;
    let mut total_codec_errors = 0u64;
    let mut total_invalid_ts = 0u64;
    let mut total_mode_changes = 0u64;

    for cycle in 0..20usize {
        let preset = PerformancePreset::ALL[cycle % PerformancePreset::ALL.len()];
        let mut settings = DesktopSettings::default();
        preset.apply(&mut settings);
        let mut h = Harness::from_settings(&settings);
        let desktop = h.desktop.clone();
        let _info = h.advertise_info();
        let neg = settings.negotiated_display();
        let w = u32::from(neg.width);
        let ht = u32::from(neg.height);

        let mut screen = h.open_screen(w, ht, default_sps_pps());
        let (_main_player, mut main_prod) = h.open_started_audio(
            StreamType::MainAudio,
            AudioType::Media,
            AudioFormat::PCM_44100_STEREO,
            44_100,
            2,
            2048,
        );
        main_prod.write(&[1111i16; 1024]);
        let (_audio_id, _) = h.desktop.audio_format().unwrap();

        if cycle > 0 {
            assert!(!h.desktop.is_current(prev_gen));
            assert!(!h.desktop.can_retain(prev_epoch));
        }

        // Valid baseline frame.
        block_on(screen.process_frame(make_encoded_frame(w, ht, 0x65, 128, Instant::now())))
            .unwrap();
        let (_, f0) = h.desktop.pop_video().unwrap();
        assert!(h.desktop.is_current(f0.generation));
        assert!(h.desktop.can_retain(f0.ownership_epoch));

        // 1) Corrupt Annex-B payload fails protocol validation without crashing.
        let bad = EncodedVideoFrame {
            pts: Pts(Instant::now()),
            width: w,
            height: ht,
            data: BytesMut::from(&[0x12, 0x34, 0x56, 0x78][..]),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        };
        assert!(matches!(
            block_on(screen.process_frame(bad)),
            Err(RtspError::ProtocolViolation(_))
        ));
        total_corrupt_rejections += 1;

        // 2) Decoder failure preserves ownership epoch, bumps generation, increments codec_errors.
        h.desktop.decoder_failed(f0.generation);
        assert!(!h.desktop.is_current(f0.generation));
        assert!(h.desktop.can_retain(f0.ownership_epoch));
        block_on(screen.process_frame(make_encoded_frame(w, ht, 0x65, 128, Instant::now())))
            .unwrap();
        let (_, f_dec_rec) = h.desktop.pop_video().unwrap();
        assert_ne!(f_dec_rec.generation, f0.generation);

        // 3) Regressed PTS forces queue reset + keyframe recovery.
        let future_anchor = Instant::now() + Duration::from_millis(120);
        let earlier = Instant::now() + Duration::from_millis(60);
        block_on(screen.process_frame(make_encoded_frame(w, ht, 0x65, 128, future_anchor)))
            .unwrap();
        block_on(screen.process_frame(make_encoded_frame(w, ht, 0x41, 128, earlier))).unwrap();
        assert!(h.desktop.pop_video().is_none());
        block_on(screen.process_frame(make_encoded_frame(w, ht, 0x65, 128, Instant::now())))
            .unwrap();
        let _ = h.desktop.pop_video().unwrap();

        // 4) Far-future PTS (+10s) is dropped on pop_video without stalling subsequent frames.
        block_on(screen.process_frame(make_encoded_frame(
            w,
            ht,
            0x65,
            128,
            Instant::now() + Duration::from_secs(10),
        )))
        .unwrap();
        assert!(h.desktop.pop_video().is_none());

        // 5) Mode ownership revocation & re-grant recovers cleanly.
        let mut rev = AirPlayModeState::default();
        rev.screen = ResourceState::AccessoryHas;
        block_on(h.receiver.on_modes(&rev));
        assert!(!h.desktop.can_retain(f0.ownership_epoch));
        rev.screen = ResourceState::ControllerHas;
        block_on(h.receiver.on_modes(&rev));

        block_on(screen.process_frame(make_encoded_frame(w, ht, 0x65, 128, Instant::now())))
            .unwrap();
        let (_, recovered) = h.desktop.pop_video().unwrap();
        prev_gen = recovered.generation;
        prev_epoch = recovered.ownership_epoch;
        recovered_cycles += 1;
        let t = desktop.telemetry();
        assert_eq!(t.codec_errors, 1);
        assert!(t.invalid_timestamps >= 2);
        assert!(t.mode_changes >= 2);
        total_codec_errors += t.codec_errors;
        total_invalid_ts += t.invalid_timestamps;
        total_mode_changes += t.mode_changes;
        assert!(desktop.lab_observation().unwrap().events.len() <= 64);
        let _ = h.drain_rtsp_count();

        drop(screen);
        drop(h);
        let mut replacement = Harness::attach(desktop.clone());
        replacement.advertise_info();
        let mut replacement_screen = replacement.open_screen(w, ht, default_sps_pps());
        block_on(replacement_screen.process_frame(make_encoded_frame(w, ht, 0x65, 128, Instant::now())))
            .unwrap();
        let (_, replacement_frame) = desktop.pop_video().unwrap();
        assert!(desktop.is_current(replacement_frame.generation));
        assert_ne!(replacement_frame.generation, prev_gen);
        assert_ne!(replacement_frame.ownership_epoch, prev_epoch);
        assert!(!desktop.is_current(prev_gen));
        assert!(!desktop.can_retain(prev_epoch));
        drop(replacement_screen);
        drop(replacement);
        assert!(desktop.pop_video().is_none());
    }

    assert_eq!(recovered_cycles, 20);
    eprintln!(
        "STABILITY_METRIC_JSON {{\"test\":\"reconnect_fault_storm\",\"cycles\":{},\"corrupt_rejections\":{},\"codec_errors_recovered\":{},\"invalid_ts_caught\":{},\"mode_changes\":{}}}",
        recovered_cycles,
        total_corrupt_rejections,
        total_codec_errors,
        total_invalid_ts,
        total_mode_changes
    );
}

#[test]
fn bounded_memory_and_queue_soak_across_sustained_load() {
    // Prepare one valid real SPS/PPS + slice payload from OpenH264 to reuse across 3,000 iterations.
    let mut enc = SyntheticEncoder::new().unwrap();
    enc.request_keyframe();
    let pkt = enc.next_packet(1, 1).unwrap().unwrap();
    let (sps_pps, slice_payload, key) = split_annex_b_for_airplay(&pkt.annex_b);
    assert!(key && !sps_pps.is_empty());

    let mut total_video_frames = 0u64;
    let mut peak_depth_observed = 0usize;
    let mut peak_bytes_observed = 0usize;

    for preset in PerformancePreset::ALL {
        let mut settings = DesktopSettings::default();
        preset.apply(&mut settings);
        let (limit_frames, limit_bytes) = (
            settings.effective_video_queue_frames(),
            settings.video_queue_bytes(),
        );
        let mut h = Harness::from_settings(&settings);
        let _ = h.advertise_info();
        let mut screen = h.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, sps_pps.clone());

        // Exercise bounded event ring (>64 transitions).
        for step in 0..80usize {
            let mut modes = AirPlayModeState::default();
            modes.turn_by_turn = if step % 2 == 0 {
                EntityEnum::Controller
            } else {
                EntityEnum::None
            };
            block_on(h.receiver.on_modes(&modes));
        }
        assert!(h.desktop.lab_observation().unwrap().events.len() <= 64);

        for idx in 0..1000u64 {
            let encoded = EncodedVideoFrame {
                pts: Pts(Instant::now()),
                width: SYNTH_WIDTH as u32,
                height: SYNTH_HEIGHT as u32,
                data: BytesMut::from(slice_payload.as_slice()),
                config: None,
                nal_offsets: None,
                is_keyframe: None,
                header_buf: BytesMut::new(),
                chacha_tag_buf: BytesMut::new(),
            };
            block_on(screen.process_frame(encoded)).unwrap();
            let diag = h.desktop.diagnostics().unwrap();
            assert!(diag.video_queue_depth <= limit_frames);
            assert!(diag.video_queue_bytes <= limit_bytes);
            peak_depth_observed = peak_depth_observed.max(diag.video_queue_depth);
            peak_bytes_observed = peak_bytes_observed.max(diag.video_queue_bytes);
            // Pop every second frame once depth builds up to verify continuous drain under load.
            if idx % 2 == 1 || diag.video_queue_depth + 1 >= limit_frames {
                while h.desktop.pop_video().is_some() {
                    total_video_frames += 1;
                }
            }
        }
        while h.desktop.pop_video().is_some() {
            total_video_frames += 1;
        }
        let end_diag = h.desktop.diagnostics().unwrap();
        assert_eq!(end_diag.video_queue_depth, 0);
        assert_eq!(end_diag.video_queue_bytes, 0);
        assert_eq!(end_diag.video_overflows, 0);
    }
    assert_eq!(total_video_frames, 3000);

    // 3,000-chunk mixed audio soak + standalone AudioConverter capacity invariance check.
    let mut conv =
        AudioConverter::new(AudioSpec::new(44_100, 2), AudioSpec::new(48_000, 2)).unwrap();
    let initial_scratch_cap = conv.input_scratch_capacity_frames();
    let mut dst_conv = vec![0i16; 512 * 2];

    let mut settings = DesktopSettings::default();
    PerformancePreset::Balanced.apply(&mut settings);
    let mut h = Harness::from_settings(&settings);
    let _ = h.advertise_info();
    let (_main_player, mut main_prod) = h.open_started_audio(
        StreamType::MainAudio,
        AudioType::Media,
        AudioFormat::PCM_44100_STEREO,
        44_100,
        2,
        16_384,
    );
    let (_alt_player, mut alt_prod) = h.open_started_audio(
        StreamType::AltAudio,
        AudioType::Default,
        AudioFormat::PCM_16000_MONO,
        16_000,
        1,
        8_192,
    );
    let mut modes = AirPlayModeState::default();
    modes.turn_by_turn = EntityEnum::Controller;
    block_on(h.receiver.on_modes(&modes));
    let (audio_id, _) = h.desktop.audio_format().unwrap();

    let mut main_buf = vec![0i16; 2048];
    let mut alt_buf = vec![0i16; 512];
    let mut mix_out = vec![0i16; 512 * 2];
    let mut phase = 0usize;

    for chunk in 0..3000u64 {
        let want = conv.needed_new_frames_for(512).min(conv.input_scratch_capacity_frames());
        fill_sine_pcm(conv.input_scratch_mut(want), &mut phase, 2, 16);
        let (_accepted, produced) = conv.convert_from_scratch(want, &mut dst_conv);
        assert_eq!(produced, 512);
        assert!(conv.input_scratch_capacity_frames() <= initial_scratch_cap);

        if main_prod.capacity() - main_prod.stat().readable >= main_buf.len() {
            fill_sine_pcm(&mut main_buf, &mut phase, 2, 16);
            main_prod.write(&main_buf);
        }
        if chunk % 50 < 10 && alt_prod.capacity() - alt_prod.stat().readable >= alt_buf.len() {
            fill_sine_pcm(&mut alt_buf, &mut phase, 1, 8);
            alt_prod.write(&alt_buf);
        }
        let epoch = h.desktop.audio_epoch(audio_id);
        assert!(PresentationSource::read_pcm_epoch(
            &h.desktop,
            audio_id,
            epoch,
            &mut mix_out
        ));
    }

    let telemetry = h.desktop.telemetry();
    assert_eq!(telemetry.main_pcm_short_frames, 0);
    eprintln!(
        "STABILITY_METRIC_JSON {{\"test\":\"bounded_soak\",\"video_frames\":{},\"audio_chunks\":3000,\"peak_depth\":{},\"peak_bytes\":{},\"converter_cap_frames\":{},\"main_pcm_short_frames\":{}}}",
        total_video_frames,
        peak_depth_observed,
        peak_bytes_observed,
        initial_scratch_cap,
        telemetry.main_pcm_short_frames
    );
}

#[test]
fn audio_and_video_latency_budget_regression_guard() {
    let base = Instant::now();
    let us = |n: u64| base + Duration::from_micros(n);

    // 1) Nominal 60 FPS Low-Latency schedule (16.667 ms period): zero misses, sub-ms jitter.
    let mut nominal = Pacing::default();
    let period_60_us = 16_667u64;
    for i in 1..=120u64 {
        let deadline = us(i * period_60_us);
        let decode_done = deadline - Duration::from_micros(2_000);
        let submit_before = deadline + Duration::from_micros(400);
        let submit_after = submit_before + Duration::from_micros(300);
        nominal.decode(decode_done, deadline);
        nominal.promoted(decode_done, submit_before);
        nominal.submission(submit_before, submit_after, Some((1, deadline)), Some(16.67));
    }
    let nom_sum = nominal.summary();
    assert_eq!(nom_sum.decode_samples, 120);
    assert_eq!(nom_sum.fresh, 120);
    assert_eq!(nom_sum.late_over_period, 0);
    assert!(nom_sum.interval_error_max_ms < 1.0);
    assert!(nom_sum.submit_late_max_ms < 2.0);

    // 2) Balanced 30 FPS schedule (33.333 ms period) with 2 deterministic jitter spikes.
    let mut jitter = Pacing::default();
    let period_30_us = 33_333u64;
    for i in 1..=60u64 {
        let deadline = us(i * period_30_us);
        let lateness_us = if i == 20 || i == 45 { 40_000 } else { 500 };
        let decode_done = deadline - Duration::from_micros(1_500);
        let submit_before = deadline + Duration::from_micros(lateness_us);
        let submit_after = submit_before + Duration::from_micros(400);
        jitter.decode(decode_done, deadline);
        jitter.promoted(decode_done, submit_before);
        jitter.submission(submit_before, submit_after, Some((1, deadline)), Some(33.33));
    }
    let jit_sum = jitter.summary();
    assert_eq!(jit_sum.fresh, 60);
    assert_eq!(jit_sum.late_over_period, 2);
    assert!(jit_sum.interval_error_max_ms >= 35.0);

    // 3) Generation change must not attribute a false interval error jump.
    let t0 = us(3_000_000);
    jitter.submission(t0, t0 + Duration::from_micros(300), Some((2, t0)), Some(33.33));
    assert_eq!(jitter.summary().interval_error_max_ms, jit_sum.interval_error_max_ms);

    eprintln!(
        "STABILITY_METRIC_JSON {{\"test\":\"pacing_guard\",\"nom_fresh\":{},\"nom_late_over_period\":{},\"nom_submit_late_max_ms\":{:.3},\"nom_interval_err_max_ms\":{:.3},\"jitter_late_over_period\":{},\"jitter_interval_err_max_ms\":{:.3}}}",
        nom_sum.fresh,
        nom_sum.late_over_period,
        nom_sum.submit_late_max_ms,
        nom_sum.interval_error_max_ms,
        jit_sum.late_over_period,
        jit_sum.interval_error_max_ms
    );
}

// Integration boundary: actual independent Desktop receivers, mock local
// AirPlay handles, genuine H.264 screen traffic and separate HID RTSP queues.
#[test]
fn split_binding_real_receivers_protocol_to_hid() {
    use catplay_carplay::msg::Command;
    use catplay_desktop::{
        input::Action,
        split::{Layout, Pane},
        split_window::Backend,
    };
    use catplay_desktop_receiver::split_binding::SplitBinding;

    fn hid(h: &mut Harness) -> Vec<Vec<u8>> {
        while let Ok(Some(_fut)) = h.task_rx.try_next() {}
        h.rtsp_drain
            .drain()
            .into_iter()
            .filter_map(|r| match Command::deserialize(&r.payload).unwrap() {
                Command::HidSendReport(report) => Some(report.hid_report.as_ref().to_vec()),
                _ => None,
            })
            .collect()
    }
    fn keyframe(encoder: &mut SyntheticEncoder) -> (Vec<u8>, Vec<u8>) {
        encoder.request_keyframe();
        let packet = encoder.next_packet(1, 1).unwrap().unwrap();
        let (cfg, slice, key) = split_annex_b_for_airplay(&packet.annex_b);
        assert!(key && !cfg.is_empty() && !slice.is_empty());
        (cfg, slice)
    }
    fn feed_at(screen: &mut dyn ScreenReceiverSink, slice: &[u8], now: Instant) {
        block_on(screen.process_frame(EncodedVideoFrame {
            pts: Pts(now),
            width: SYNTH_WIDTH as u32,
            height: SYNTH_HEIGHT as u32,
            data: BytesMut::from(slice),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        }))
        .unwrap();
    }
    fn feed(screen: &mut dyn ScreenReceiverSink, slice: &[u8]) {
        feed_at(screen, slice, Instant::now());
    }
    fn settle(binding: &mut SplitBinding, now: Instant) {
        let timeout = Instant::now() + Duration::from_secs(10);
        loop {
            let [a, b] = binding.poll(now);
            a.unwrap();
            b.unwrap();
            if !binding.decoding(Pane::A) && !binding.decoding(Pane::B) {
                break;
            }
            assert!(Instant::now() < timeout, "decode lane did not settle");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn tick(binding: &mut SplitBinding) {
        settle(binding, Instant::now() + Duration::from_millis(500));
    }
    let mut settings_a = DesktopSettings::default();
    settings_a.display_width = 800;
    settings_a.display_height = 480;
    let mut settings_b = settings_a.clone();
    settings_b.display_width = 960;
    settings_b.display_height = 576;
    let mut a = Harness::from_settings(&settings_a);
    let mut b = Harness::from_settings(&settings_b);
    a.advertise_info();
    b.advertise_info();
    let mut ea = SyntheticEncoder::new().unwrap();
    let mut eb = SyntheticEncoder::new().unwrap();
    for _ in 0..6 {
        eb.next_packet(1, 1).unwrap();
    }
    let (ca, fa) = keyframe(&mut ea);
    let (cb, fb) = keyframe(&mut eb);
    let mut sa = a.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, ca);
    let mut sb = b.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, cb);
    let mut binding = SplitBinding::default();
    binding.bind(Pane::A, a.desktop.clone()).unwrap();
    assert!(binding.bind(Pane::B, a.desktop.clone()).is_err());
    binding.bind(Pane::B, b.desktop.clone()).unwrap();
    assert!(binding.session(Pane::A).is_none());
    // Future A frame is pending while B can present immediately. Use
    // explicit timestamps, not sleeps or wall-clock performance assumptions.
    let now = Instant::now();
    let future = now + Duration::from_millis(200);
    feed_at(sa.as_mut(), &fa, future);
    feed_at(sb.as_mut(), &fb, now);
    settle(&mut binding, now);
    assert!(binding.session(Pane::A).is_none());
    assert!(binding.session(Pane::B).is_some());
    settle(&mut binding, future);
    let old_a = binding.session(Pane::A).unwrap();
    let old_b = binding.session(Pane::B).unwrap();
    assert_eq!(old_a.generation, old_b.generation);
    let mut pixels = vec![0; 400 * 160];
    assert_eq!(
        Backend::compose(&mut binding, Layout::SideBySide, (400, 160), &mut pixels),
        [Some(old_a), Some(old_b)]
    );
    assert_ne!(pixels[80 * 400 + 100], pixels[80 * 400 + 300]);
    assert_ne!(pixels[80 * 400 + 100], 0);
    assert_ne!(pixels[80 * 400 + 300], 0);

    hid(&mut a);
    hid(&mut b);
    let rects = Layout::SideBySide.rects(400, 160);
    let ta = binding.begin_visible(old_a, 1, rects, 100., 80.).unwrap();
    let tb = binding.begin(2, rects, 300., 80.).unwrap();
    assert_eq!(ta.session, old_a);
    assert_eq!(tb.session, old_b);
    assert_eq!(ta.point, (400, 240));
    assert_eq!(tb.point, (480, 288));
    assert_eq!(
        hid(&mut a),
        vec![
            TouchScreenSingleReport::new(true, 400, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    assert_eq!(
        hid(&mut b),
        vec![
            TouchScreenSingleReport::new(true, 480, 288)
                .to_bytes()
                .to_vec()
        ]
    );
    let drag = binding.update(1, rects, Some((390., 80.)), true).unwrap();
    assert_eq!(drag.session, old_a);
    assert_eq!(drag.point.0, 800);
    assert_eq!(
        hid(&mut a),
        vec![
            TouchScreenSingleReport::new(true, 800, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    assert!(hid(&mut b).is_empty());
    assert!(!binding.keyboard(old_a, Action::Select));
    assert!(binding.keyboard(old_b, Action::Select));
    assert!(hid(&mut a).is_empty());
    assert_eq!(hid(&mut b).len(), 2); // press + neutral HID pulse

    // Stage new negotiated geometry while A still owns its screen. The
    // pending settings must not change the advertised/current HID mapping.
    assert!(a.desktop.set_negotiated_display(1200, 720, 30));
    assert!(a.desktop.reconnect_required());
    let staged_info = a.advertise_info();
    assert_eq!(
        (
            staged_info.displays[0].width_pixels,
            staged_info.displays[0].height_pixels
        ),
        (800, 480)
    );
    assert_eq!(binding.session(Pane::A), Some(old_a));

    // A loses ownership while a contact is held. The receiver itself emits
    // the neutral report; the adapter must not deliver another to B/new A.
    let mut mode = AirPlayModeState::default();
    mode.screen = ResourceState::AccessoryHas;
    block_on(a.receiver.on_modes(&mode));
    assert!(binding.session(Pane::A).is_none());
    assert_eq!(binding.session(Pane::B), Some(old_b));
    assert_eq!(
        hid(&mut a),
        vec![
            TouchScreenSingleReport::new(false, 800, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    assert!(hid(&mut b).is_empty());
    assert!(binding.update(1, rects, Some((100., 80.)), true).is_none());
    assert_eq!(
        Backend::compose(&mut binding, Layout::SideBySide, (400, 160), &mut pixels),
        [None, Some(old_b)]
    );
    assert!(
        pixels
            .chunks_exact(400)
            .all(|r| r[..200].iter().all(|p| *p == 0))
    );
    assert!(
        pixels
            .chunks_exact(400)
            .any(|r| r[200..].iter().any(|p| *p != 0))
    );
    // The unaffected peer advances while A is revoked. Compare the rendered
    // raster, not just presence of a retained frame.
    let b_before = pixels.clone();
    for _ in 0..6 {
        eb.next_packet(1, 1).unwrap();
    }
    let (_, fb2) = keyframe(&mut eb);
    feed(sb.as_mut(), &fb2);
    tick(&mut binding);
    assert_eq!(binding.session(Pane::B), Some(old_b));
    assert!(binding.compose(Layout::SideBySide, 400, 160, &mut pixels));
    assert_ne!(pixels, b_before);

    mode.screen = ResourceState::ControllerHas;
    block_on(a.receiver.on_modes(&mode));
    let (_, fa2) = keyframe(&mut ea);
    feed(sa.as_mut(), &fa2);
    tick(&mut binding);
    let reacquired = binding.session(Pane::A).unwrap();
    assert_ne!(reacquired, old_a);
    assert_eq!(binding.session(Pane::B), Some(old_b));
    assert!(!binding.keyboard(old_a, Action::Select));
    // A mere screen ownership transition is not a protocol reconnect.
    // The pending geometry remains staged until the old handle is closed.
    assert!(a.desktop.reconnect_required());
    let old_mapping = binding
        .begin_visible(reacquired, 1, rects, 100., 80.)
        .unwrap();
    assert_eq!(old_mapping.point, (400, 240));
    assert_eq!(
        hid(&mut a),
        vec![
            TouchScreenSingleReport::new(true, 400, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    binding.update(1, rects, None, false).unwrap();
    assert_eq!(
        hid(&mut a),
        vec![
            TouchScreenSingleReport::new(false, 400, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    assert!(hid(&mut b).is_empty());
    // Explicit decoder error affects A only, including its retained raster.
    a.desktop.decoder_failed(reacquired.generation);
    assert!(binding.session(Pane::A).is_none());
    assert_eq!(binding.session(Pane::B), Some(old_b));

    // Same logical Desktop, fresh receiver handle and screen session.
    // Reconnect must allocate another pane incarnation without rebinding.
    assert!(binding.compose(Layout::SideBySide, 400, 160, &mut pixels));
    let retained_b: Vec<_> = pixels
        .chunks_exact(400)
        .flat_map(|r| r[200..].iter().copied())
        .collect();
    let desktop_a = a.desktop.clone();
    drop(sa);
    drop(a);
    let mut reconnect = Harness::attach(desktop_a);
    let info = reconnect.advertise_info();
    assert_eq!(
        (
            info.displays[0].width_pixels,
            info.displays[0].height_pixels
        ),
        (1200, 720)
    );
    assert!(!reconnect.desktop.reconnect_required());
    let (cfg, frame) = keyframe(&mut ea);
    let mut reconnect_screen = reconnect.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, cfg);
    feed(reconnect_screen.as_mut(), &frame);
    tick(&mut binding);
    let reconnected = binding.session(Pane::A).unwrap();
    assert!(reconnected.incarnation > reacquired.incarnation);
    assert_eq!(binding.session(Pane::B), Some(old_b));
    assert!(!binding.keyboard(old_a, Action::Select));
    assert!(hid(&mut reconnect).is_empty());

    assert_eq!(
        Backend::compose(&mut binding, Layout::SideBySide, (400, 160), &mut pixels),
        [Some(reconnected), Some(old_b)]
    );
    assert!(
        pixels
            .chunks_exact(400)
            .flat_map(|r| r[200..].iter().copied())
            .eq(retained_b)
    );
    let resized = binding
        .begin_visible(reconnected, 1, rects, 100., 80.)
        .unwrap();
    assert_eq!(resized.point, (600, 360));
    assert_eq!(
        hid(&mut reconnect),
        vec![
            TouchScreenSingleReport::new(true, 600, 360)
                .to_bytes()
                .to_vec()
        ]
    );
    assert!(hid(&mut b).is_empty());

    // Replace A with a new actual receiver whose local numeric generation
    // overlaps the original. Its RTSP queue must never receive old releases.
    let mut replacement = Harness::from_settings(&settings_a);
    replacement.advertise_info();
    let (cfg, frame) = keyframe(&mut ea);
    let mut replacement_screen =
        replacement.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, cfg);
    // Healthy replacement while A and B both have captured contacts.
    // The outgoing receiver receives exactly one neutral report; its
    // replacement never sees the previous pointer's release.
    binding.bind(Pane::A, replacement.desktop.clone()).unwrap();
    assert_eq!(
        hid(&mut reconnect),
        vec![
            TouchScreenSingleReport::new(false, 600, 360)
                .to_bytes()
                .to_vec()
        ]
    );
    assert!(hid(&mut replacement).is_empty());
    assert!(hid(&mut b).is_empty());
    feed(replacement_screen.as_mut(), &frame);
    tick(&mut binding);
    let new_a = binding.session(Pane::A).unwrap();
    assert_eq!(new_a.generation, old_a.generation);
    assert!(new_a.incarnation > reconnected.incarnation);
    assert!(!binding.keyboard(old_a, Action::Select));
    assert!(binding.update(1, rects, None, false).is_none());
    assert!(hid(&mut replacement).is_empty());
    assert_eq!(binding.session(Pane::B), Some(old_b));
    assert!(binding.compose(Layout::Stacked, 400, 160, &mut pixels));
    assert!(pixels[..80 * 400].iter().any(|p| *p != 0));
    assert!(pixels[80 * 400..].iter().any(|p| *p != 0));
    assert!(binding.update(2, rects, Some((300., 80.)), false).is_some());
    assert_eq!(
        hid(&mut b),
        vec![
            TouchScreenSingleReport::new(false, 480, 288)
                .to_bytes()
                .to_vec()
        ]
    );

    // Even a completion already queued (but not consumed) remains owned by
    // the old binding. Rebind before polling it; the replacement must start
    // with its own IDR even when local generation numbers are identical.
    let (_, late) = keyframe(&mut ea);
    feed(replacement_screen.as_mut(), &late);
    let [a_poll, b_poll] = binding.poll(Instant::now());
    a_poll.unwrap();
    b_poll.unwrap();
    assert!(binding.decoding(Pane::A));
    let mut final_receiver = Harness::from_settings(&settings_a);
    final_receiver.advertise_info();
    let (cfg, fresh) = keyframe(&mut ea);
    let mut final_screen = final_receiver.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, cfg);
    binding
        .bind(Pane::A, final_receiver.desktop.clone())
        .unwrap();
    assert!(binding.session(Pane::A).is_none());
    assert!(binding.decoding(Pane::A)); // no extra lane
    feed(final_screen.as_mut(), &fresh);
    tick(&mut binding);
    let final_session = binding.session(Pane::A).unwrap();
    assert_eq!(final_session.generation, new_a.generation);
    assert!(final_session.incarnation > new_a.incarnation);
    assert_eq!(binding.session(Pane::B), Some(old_b));
    assert!(hid(&mut final_receiver).is_empty());

    // The native backend may receive an input against the previous buffer.
    // Even when receiver-local generation overlaps, old tags cannot reach
    // the new receiver. Cancellation releases the exact accepted contact.
    assert_eq!(
        Backend::compose(&mut binding, Layout::SideBySide, (400, 160), &mut pixels),
        [Some(final_session), Some(old_b)]
    );
    assert!(!Backend::current(&mut binding, new_a));
    Backend::begin(&mut binding, new_a, rects, 100., 80.);
    assert!(hid(&mut final_receiver).is_empty());
    Backend::begin(&mut binding, final_session, rects, 100., 80.);
    assert_eq!(
        hid(&mut final_receiver),
        vec![
            TouchScreenSingleReport::new(true, 400, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    assert_eq!(Backend::focus(&mut binding), Some(final_session));
    Backend::cancel_input(&mut binding);
    assert_eq!(
        hid(&mut final_receiver),
        vec![
            TouchScreenSingleReport::new(false, 400, 240)
                .to_bytes()
                .to_vec()
        ]
    );
    assert_eq!(Backend::focus(&mut binding), None);
    Backend::update(&mut binding, rects, Some((100., 80.)), true);
    assert!(hid(&mut final_receiver).is_empty());
    assert!(hid(&mut b).is_empty());
}

#[test]
fn split_microphone_focus_fences_real_recorder_leases() {
    use catplay_carplay::audio::{
        AudioRecorderBox, AudioRecorderControl, AudioRecorderEvent, AudioStreamBasicDescription,
        RingBuffer,
    };
    use catplay_desktop::{split::Pane, split_window::Backend};
    use catplay_desktop_mic::{MicrophoneConfig, MicrophonePermission, SyntheticMicrophoneSource};
    use catplay_desktop_receiver::{Desktop, split_binding::SplitBinding};

    fn source() -> Desktop {
        Desktop::with_microphone_source(MicrophonePermission::grant_user_consent(), || {
            (
                MicrophoneConfig::default(),
                SyntheticMicrophoneSource::new(),
            )
        })
    }
    fn screen(h: &mut Harness) -> Box<dyn ScreenReceiverSink> {
        let mut mode = AirPlayModeState::default();
        mode.screen = ResourceState::ControllerHas;
        mode.main_audio = ResourceState::ControllerHas;
        block_on(h.receiver.on_modes(&mode));
        h.advertise_info();
        let mut encoder = SyntheticEncoder::new().unwrap();
        encoder.request_keyframe();
        let packet = encoder.next_packet(1, 1).unwrap().unwrap();
        let (cfg, slice, key) = split_annex_b_for_airplay(&packet.annex_b);
        assert!(key && !cfg.is_empty());
        let mut screen = h.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, cfg);
        block_on(screen.process_frame(EncodedVideoFrame {
            pts: Pts(Instant::now()),
            width: SYNTH_WIDTH as u32,
            height: SYNTH_HEIGHT as u32,
            data: BytesMut::from(slice.as_slice()),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        }))
        .unwrap();
        screen
    }
    fn settle(binding: &mut SplitBinding) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let now = Instant::now() + Duration::from_millis(500);
        loop {
            let [a, b] = binding.poll(now);
            a.unwrap();
            b.unwrap();
            if !binding.decoding(Pane::A) && !binding.decoding(Pane::B) {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
    fn open(
        h: &mut Harness,
        format: AudioStreamBasicDescription,
    ) -> Result<AudioRecorderBox<i16>, RtspError> {
        block_on(h.receiver.open_microphone(
            StreamType::MainAudio,
            AudioType::SpeechRecognition,
            format,
        ))
    }
    fn start(
        mic: &mut AudioRecorderBox<i16>,
        format: AudioStreamBasicDescription,
    ) -> AudioRecorderControl {
        let (ring, _consumer) = RingBuffer::spsc(64);
        let control = AudioRecorderControl::default();
        mic.init(ring, format, control.clone()).unwrap();
        mic.on_event(AudioRecorderEvent::Start);
        assert!(control.is_running());
        control
    }
    let format = AudioStreamBasicDescription::fill_pcm(16000, 16, 16, 1, false);
    let mut a = Harness::attach(source());
    let mut b = Harness::attach(source());
    let mut binding = SplitBinding::default();
    binding.bind(Pane::A, a.desktop.clone()).unwrap();
    binding.bind(Pane::B, b.desktop.clone()).unwrap();
    let _sa = screen(&mut a);
    let mut screen_b = screen(&mut b);
    settle(&mut binding);
    let sa = binding.session(Pane::A).unwrap();
    let sb = binding.session(Pane::B).unwrap();
    assert_eq!(sa.generation, sb.generation);
    // Negotiation remains based on explicit consent; focus gates recorder
    // creation, not playback or advertised capability.
    let _pa = block_on(a.receiver.open_audio(
        Duration::ZERO,
        StreamType::MainAudio,
        AudioType::SpeechRecognition,
        AudioFormat::PCM_16000_MONO,
        format,
        true,
    ))
    .unwrap();
    let _pb = block_on(b.receiver.open_audio(
        Duration::ZERO,
        StreamType::MainAudio,
        AudioType::SpeechRecognition,
        AudioFormat::PCM_16000_MONO,
        format,
        true,
    ))
    .unwrap();
    assert!(open(&mut a, format).is_err());
    assert!(open(&mut b, format).is_err());
    let ga = binding.grant_microphone(Some(sa)).unwrap().unwrap();
    assert!(binding.microphone_grant_valid(ga));
    let mut ma = open(&mut a, format).unwrap();
    let ca = start(&mut ma, format);
    assert!(open(&mut b, format).is_err());

    // A second presenter cannot claim an already bound Desktop or revoke
    // its grant. Same-pane rebind is idempotent, preserving the live lease.
    let mut second = SplitBinding::default();
    assert!(second.bind(Pane::A, a.desktop.clone()).is_err());
    binding.bind(Pane::A, a.desktop.clone()).unwrap();
    assert!(binding.microphone_grant_valid(ga));
    assert!(ca.is_running());
    assert_eq!(binding.session(Pane::A), Some(sa));

    let gb = binding.grant_microphone(Some(sb)).unwrap().unwrap();
    assert!(ca.is_failed());
    assert!(!binding.microphone_grant_valid(ga));
    assert!(open(&mut a, format).is_err());
    let mut mb = open(&mut b, format).unwrap();
    let cb = start(&mut mb, format);
    let ga2 = binding.grant_microphone(Some(sa)).unwrap().unwrap();
    assert_ne!(ga, ga2);
    assert!(cb.is_failed());
    assert!(!binding.microphone_grant_valid(gb));
    ma.on_event(AudioRecorderEvent::Start);
    assert!(!ca.is_running());
    let mut ma2 = open(&mut a, format).unwrap();
    let ca2 = start(&mut ma2, format);
    assert!(binding.microphone_grant_valid(ga2));

    // A protocol generation reset fences capture immediately, before any
    // UI poll. The peer retains its independently bound projection.
    a.desktop.decoder_failed(sa.generation);
    assert!(ca2.is_failed());
    assert!(open(&mut a, format).is_err());
    assert!(!binding.microphone_grant_valid(ga2));
    assert!(binding.grant_microphone(Some(sa)).is_err());
    assert_eq!(binding.session(Pane::B), Some(sb));

    let gb2 = binding.grant_microphone(Some(sb)).unwrap().unwrap();
    let mut mb2 = open(&mut b, format).unwrap();
    let cb2 = start(&mut mb2, format);
    binding.unbind(Pane::B);
    assert!(cb2.is_failed());
    assert!(!binding.microphone_grant_valid(gb2));
    assert!(b.desktop.microphone_enabled()); // consent not destroyed
    assert!(open(&mut b, format).is_err()); // unbind cannot restore implicit permission

    // Move B to a different binding without reconnecting its protocol stream.
    // Old session and grant tags must never become valid again even though
    // pane, local generation and grant counters can overlap.
    second.bind(Pane::B, b.desktop.clone()).unwrap();
    let mut encoder = SyntheticEncoder::new().unwrap();
    encoder.request_keyframe();
    let packet = encoder.next_packet(1, 1).unwrap().unwrap();
    let (_, slice, key) = split_annex_b_for_airplay(&packet.annex_b);
    assert!(key);
    block_on(screen_b.process_frame(EncodedVideoFrame {
        pts: Pts(Instant::now()),
        width: SYNTH_WIDTH as u32,
        height: SYNTH_HEIGHT as u32,
        data: BytesMut::from(slice.as_slice()),
        config: None,
        nal_offsets: None,
        is_keyframe: None,
        header_buf: BytesMut::new(),
        chacha_tag_buf: BytesMut::new(),
    }))
    .unwrap();
    settle(&mut second);
    let moved = second.session(Pane::B).unwrap();
    assert_eq!(moved.generation, sb.generation);
    assert_ne!(moved.incarnation, sb.incarnation);
    assert!(second.grant_microphone(Some(sb)).is_err());
    assert!(open(&mut b, format).is_err());
    let fresh = second.grant_microphone(Some(moved)).unwrap().unwrap();
    assert!(!second.microphone_grant_valid(gb2));
    assert!(second.microphone_grant_valid(fresh));
    let mut latest = open(&mut b, format).unwrap();
    let control = start(&mut latest, format);
    // Transient input cancellation from focus, resize or layout changes is
    // not a presenter exit and must not touch capture grants.
    Backend::cancel_input(&mut second);
    assert!(control.is_running());
    assert!(second.microphone_grant_valid(fresh));
    // Terminal presenter exit revokes the lease synchronously even though the
    // caller retains the binding; receivers stay bound and consent persists.
    Backend::finish(&mut second);
    assert!(control.is_failed());
    assert!(!second.microphone_grant_valid(fresh));
    assert!(open(&mut b, format).is_err());
    assert!(b.desktop.microphone_enabled());
    assert_eq!(second.session(Pane::B), Some(moved));
    // Reopening the presenter requires an explicit new grant.
    let reopened = second.grant_microphone(Some(moved)).unwrap().unwrap();
    assert_ne!(fresh, reopened);
    let mut latest = open(&mut b, format).unwrap();
    let control = start(&mut latest, format);
    drop(second);
    assert!(control.is_failed());
    assert!(open(&mut b, format).is_err());
}

#[test]
fn split_speaker_focus_fences_two_real_receivers_and_leaves_mic_and_protocol_intact() {
    use catplay_carplay::audio::{
        AudioPlayerEvent, AudioRecorderBox, AudioRecorderControl, AudioRecorderEvent,
        AudioStreamBasicDescription, RingBuffer,
    };
    use catplay_desktop::{split::Pane, split_window::Backend};
    use catplay_desktop_mic::{MicrophoneConfig, MicrophonePermission, SyntheticMicrophoneSource};
    use catplay_desktop_receiver::{Desktop, split_binding::SplitBinding};

    fn source() -> Desktop {
        Desktop::with_microphone_source(MicrophonePermission::grant_user_consent(), || {
            (
                MicrophoneConfig::default(),
                SyntheticMicrophoneSource::new(),
            )
        })
    }
    fn keyframe() -> (Vec<u8>, Vec<u8>) {
        let mut encoder = SyntheticEncoder::new().unwrap();
        encoder.request_keyframe();
        let packet = encoder.next_packet(1, 1).unwrap().unwrap();
        let (cfg, slice, key) = split_annex_b_for_airplay(&packet.annex_b);
        assert!(key && !cfg.is_empty() && !slice.is_empty());
        (cfg, slice)
    }
    fn feed(screen: &mut dyn ScreenReceiverSink, slice: &[u8]) {
        block_on(screen.process_frame(EncodedVideoFrame {
            pts: Pts(Instant::now()),
            width: SYNTH_WIDTH as u32,
            height: SYNTH_HEIGHT as u32,
            data: BytesMut::from(slice),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        }))
        .unwrap();
    }
    fn screen(h: &mut Harness) -> Box<dyn ScreenReceiverSink> {
        let mut mode = AirPlayModeState::default();
        mode.screen = ResourceState::ControllerHas;
        mode.main_audio = ResourceState::ControllerHas;
        block_on(h.receiver.on_modes(&mode));
        h.advertise_info();
        let (cfg, slice) = keyframe();
        let mut screen = h.open_screen(SYNTH_WIDTH as u32, SYNTH_HEIGHT as u32, cfg);
        feed(screen.as_mut(), &slice);
        screen
    }
    fn settle(binding: &mut SplitBinding) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let now = Instant::now() + Duration::from_millis(500);
        loop {
            let [a, b] = binding.poll(now);
            a.unwrap();
            b.unwrap();
            if !binding.decoding(Pane::A) && !binding.decoding(Pane::B) {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
    fn open_mic(
        h: &mut Harness,
        format: AudioStreamBasicDescription,
    ) -> Result<AudioRecorderBox<i16>, RtspError> {
        block_on(h.receiver.open_microphone(
            StreamType::MainAudio,
            AudioType::SpeechRecognition,
            format,
        ))
    }
    fn start_mic(
        mic: &mut AudioRecorderBox<i16>,
        format: AudioStreamBasicDescription,
    ) -> AudioRecorderControl {
        let (ring, _consumer) = RingBuffer::spsc(64);
        let control = AudioRecorderControl::default();
        mic.init(ring, format, control.clone()).unwrap();
        mic.on_event(AudioRecorderEvent::Start);
        assert!(control.is_running());
        control
    }
    fn protocol(d: &Desktop) -> (bool, bool, Option<u64>, bool, bool) {
        let o = PresentationSource::lab_observation(d).unwrap().session;
        (
            o.main_owned,
            o.alt_owned,
            o.generation,
            o.connected,
            o.reconnect_required,
        )
    }

    let format = AudioStreamBasicDescription::fill_pcm(48000, 16, 16, 2, false);
    let mic_format = AudioStreamBasicDescription::fill_pcm(16000, 16, 16, 1, false);
    let mut a = Harness::attach(source());
    let mut b = Harness::attach(source());
    let mut binding = SplitBinding::default();
    binding.bind(Pane::A, a.desktop.clone()).unwrap();
    binding.bind(Pane::B, b.desktop.clone()).unwrap();
    let mut screen_a = screen(&mut a);
    let screen_b = screen(&mut b);
    settle(&mut binding);
    let sa = binding.session(Pane::A).unwrap();
    let sb = binding.session(Pane::B).unwrap();

    // Two live duplex main streams. Both receivers run the same local sequence,
    // so their numeric output ids intentionally overlap.
    let open_duplex = |h: &mut Harness| {
        let mut player = block_on(h.receiver.open_audio(
            Duration::ZERO,
            StreamType::MainAudio,
            AudioType::SpeechRecognition,
            AudioFormat::PCM_48000_STEREO,
            format,
            true,
        ))
        .unwrap();
        let (producer, consumer) = RingBuffer::<i16>::spsc(4096);
        player.init(consumer, format).unwrap();
        player.on_event(AudioPlayerEvent::Start);
        (player, producer)
    };
    let (mut player_a, mut prod_a) = open_duplex(&mut a);
    let (mut player_b, mut prod_b) = open_duplex(&mut b);
    let (id_a, _) = a.desktop.audio_format().unwrap();
    let (id_b, _) = b.desktop.audio_format().unwrap();
    assert_eq!(id_a, id_b, "test requires overlapping numeric stream ids");
    let mut out = [7i16; 8];

    // No implicit speaker grant from protocol audio ownership.
    prod_a.write(&[1000; 8]);
    prod_b.write(&[2000; 8]);
    let epoch_a = a.desktop.audio_epoch(id_a);
    assert!(!PresentationSource::read_pcm_epoch(&a.desktop, id_a, epoch_a, &mut out));
    assert_eq!(out, [0; 8]);

    // Speaker focus is exclusive and never mutates protocol/pairing state.
    let protocol_a = protocol(&a.desktop);
    let ga = binding.grant_speaker(Some(sa)).unwrap().unwrap();
    assert!(binding.speaker_grant_valid(ga));
    assert_eq!(protocol_a, protocol(&a.desktop), "speaker focus mutated protocol state");
    assert!(PresentationSource::speaker_output_owned(&a.desktop));
    assert!(!PresentationSource::speaker_output_owned(&b.desktop));
    let epoch_a = a.desktop.audio_epoch(id_a);
    prod_a.write(&[1000; 8]);
    assert!(PresentationSource::read_pcm_epoch(&a.desktop, id_a, epoch_a, &mut out));
    assert!(out.iter().any(|&v| v != 0));
    let epoch_b = b.desktop.audio_epoch(id_b);
    out = [7; 8];
    assert!(!PresentationSource::read_pcm_epoch(&b.desktop, id_b, epoch_b, &mut out));
    assert_eq!(out, [0; 8]);

    // Move the exclusive grant. Queued A output is invalidated synchronously;
    // an old A callback can never consume B's ring even with equal numeric ids.
    prod_a.write(&[1500; 8]);
    let stale_epoch_a = a.desktop.audio_epoch(id_a);
    let gb = binding.grant_speaker(Some(sb)).unwrap().unwrap();
    assert!(!binding.speaker_grant_valid(ga));
    assert!(binding.speaker_grant_valid(gb));
    out = [7; 8];
    assert!(!PresentationSource::read_pcm_epoch(&a.desktop, id_a, stale_epoch_a, &mut out));
    assert_eq!(out, [0; 8]);
    prod_b.write(&[2000; 8]);
    let epoch_b = b.desktop.audio_epoch(id_b);
    assert!(PresentationSource::read_pcm_epoch(&b.desktop, id_b, epoch_b, &mut out));
    assert!(out.iter().any(|&v| v != 0));

    // A/B/A: the old A grant and callback stay dead after regranting A.
    let ga2 = binding.grant_speaker(Some(sa)).unwrap().unwrap();
    assert_ne!(ga, ga2);
    assert!(!binding.speaker_grant_valid(gb));
    prod_a.write(&[3000; 8]);
    let fresh_epoch_a = a.desktop.audio_epoch(id_a);
    out = [7; 8];
    assert!(!PresentationSource::read_pcm_epoch(&a.desktop, id_a, stale_epoch_a, &mut out));
    assert_eq!(out, [0; 8]);
    assert!(PresentationSource::read_pcm_epoch(&a.desktop, id_a, fresh_epoch_a, &mut out));
    assert!(out.iter().any(|&v| v != 0));

    // Speaker and microphone grants stay independent on the same receivers.
    let gm = binding.grant_microphone(Some(sb)).unwrap().unwrap();
    assert!(binding.speaker_grant_valid(ga2));
    let mut mic_b = open_mic(&mut b, mic_format).unwrap();
    let control_b = start_mic(&mut mic_b, mic_format);
    let gb2 = binding.grant_speaker(Some(sb)).unwrap().unwrap();
    assert!(!binding.speaker_grant_valid(ga2));
    assert!(binding.speaker_grant_valid(gb2));
    assert!(binding.microphone_grant_valid(gm));
    assert!(control_b.is_running(), "speaker regrant revoked microphone");
    let gm2 = binding.grant_microphone(Some(sa)).unwrap().unwrap();
    assert!(control_b.is_failed(), "microphone switch did not revoke old lease");
    assert!(binding.speaker_grant_valid(gb2), "microphone switch revoked speaker");
    assert!(binding.microphone_grant_valid(gm2));

    // A decoder failure fences both focus channels for that receiver before
    // the next UI poll.
    let ga3 = binding.grant_speaker(Some(sa)).unwrap().unwrap();
    let current_a = binding.session(Pane::A).unwrap();
    a.desktop.decoder_failed(current_a.generation);
    assert!(!binding.speaker_grant_valid(ga3));
    assert!(!binding.microphone_grant_valid(gm2));
    out = [7; 8];
    assert!(!PresentationSource::read_pcm_epoch(
        &a.desktop,
        id_a,
        a.desktop.audio_epoch(id_a),
        &mut out
    ));
    assert_eq!(out, [0; 8]);

    // Recover, then prove removal/replacement requires a fresh incarnation and
    // an explicit new grant; old sessions and grants never become valid again.
    let (_, slice) = keyframe();
    feed(screen_a.as_mut(), &slice);
    settle(&mut binding);
    let sa2 = binding.session(Pane::A).unwrap();
    assert_ne!(sa2.incarnation, current_a.incarnation);
    assert!(binding.grant_speaker(Some(current_a)).is_err());
    let ga4 = binding.grant_speaker(Some(sa2)).unwrap().unwrap();
    binding.unbind(Pane::A);
    assert!(!binding.speaker_grant_valid(ga4));
    assert!(!PresentationSource::speaker_output_owned(&a.desktop));
    binding.bind(Pane::A, a.desktop.clone()).unwrap();
    let (_, slice) = keyframe();
    feed(screen_a.as_mut(), &slice);
    settle(&mut binding);
    let sa3 = binding.session(Pane::A).unwrap();
    assert_ne!(sa3.incarnation, sa2.incarnation);
    assert!(binding.grant_speaker(Some(sa2)).is_err());
    let ga5 = binding.grant_speaker(Some(sa3)).unwrap().unwrap();
    assert!(binding.speaker_grant_valid(ga5));

    // Terminal presenter exit revokes synchronously while receivers stay
    // bound and persistent microphone consent is untouched.
    Backend::finish(&mut binding);
    assert!(!binding.speaker_grant_valid(ga5));
    assert!(!PresentationSource::speaker_output_owned(&a.desktop));
    assert!(a.desktop.microphone_enabled());
    assert!(open_mic(&mut a, mic_format).is_err());

    player_a.on_event(AudioPlayerEvent::Stop);
    player_b.on_event(AudioPlayerEvent::Stop);
    let _ = (screen_b, prod_b);
}
