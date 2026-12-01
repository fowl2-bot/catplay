//! Synthetic-only native desktop smoke. No radio or receiver connection.
use catplay_desktop::{
    Frame, PcmFormat, PresentationSource, bootstrap,
    presentation::run_source_with_shutdown,
    software::{HEIGHT, SyntheticEncoder, SyntheticVideo, WIDTH},
};
use std::{
    error::Error,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

struct Video {
    encoder: SyntheticEncoder,
    ownership_epoch: u64,
    generation: u64,
    next: Instant,
}
struct Synthetic {
    video: Mutex<Video>,
    phase: Mutex<f32>,
}
impl Synthetic {
    fn new() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            video: Mutex::new(Video {
                encoder: SyntheticEncoder::new()?,
                ownership_epoch: 1,
                generation: 1,
                next: Instant::now(),
            }),
            phase: Mutex::new(0.),
        })
    }
}
impl PresentationSource for Synthetic {
    fn pop_video(&self) -> Option<(Instant, Frame)> {
        let mut v = self.video.lock().unwrap();
        let now = Instant::now();
        if now < v.next {
            return None;
        }
        let generation = v.generation;
        let ownership_epoch = v.ownership_epoch;
        v.next = now + Duration::from_micros(33333);
        match v.encoder.next_packet(ownership_epoch, generation) {
            Ok(Some(packet)) => Some((now, packet)),
            Ok(None) => None,
            Err(e) => {
                eprintln!("synthetic encoder: {e}");
                v.generation += 1;
                v.encoder.request_keyframe();
                None
            }
        }
    }
    fn is_current(&self, generation: u64) -> bool {
        self.video.lock().unwrap().generation == generation
    }
    fn can_retain(&self, ownership_epoch: u64) -> bool {
        self.video.lock().unwrap().ownership_epoch == ownership_epoch
    }
    fn decoder_failed(&self, generation: u64) {
        let mut v = self.video.lock().unwrap();
        if generation == v.generation {
            v.generation += 1;
            v.encoder.request_keyframe();
        }
    }
    fn send_touch(&self, generation: u64, report: [u8; 5]) -> bool {
        if !self.is_current(generation) {
            return false;
        }
        println!("synthetic HID {report:02x?}");
        true
    }
    fn audio_format(&self) -> Option<PcmFormat> {
        Some(PcmFormat {
            id: 1,
            rate: 48000,
            channels: 2,
        })
    }
    fn read_pcm(&self, id: u64, out: &mut [i16]) {
        out.fill(0);
        if id != 1 {
            return;
        }
        let Ok(mut phase) = self.phase.try_lock() else {
            return;
        };
        let step = 440. * std::f32::consts::TAU / 48000.;
        for frame in out.chunks_mut(2) {
            frame.fill((phase.sin() * 819.) as i16);
            *phase = (*phase + step) % std::f32::consts::TAU;
        }
    }
    fn display_size(&self) -> (u16, u16) {
        (WIDTH as u16, HEIGHT as u16)
    }
}

fn report_error(err: &dyn Error) {
    eprintln!("catplay-desktop: {err}");
    let mut source = err.source();
    while let Some(cause) = source {
        eprintln!("  caused by: {cause}");
        source = cause.source();
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    bootstrap::install_shutdown_handlers().map_err(|e| -> Box<dyn Error> { format!("install shutdown handlers: {e}").into() })?;
    let shutdown = bootstrap::shutdown_flag();

    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|s| s == "--audio-helper-session") {
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        {
            let code = catplay_desktop::audio_session::run_audio_helper_session_from_env();
            std::process::exit(code);
        }
        #[cfg(not(all(target_os = "linux", feature = "desktop")))]
        {
            return Err("audio helper session is only supported on Linux desktop builds".into());
        }
    }
    let headless = args.iter().any(|s| s == "--headless");
    let play_audio = args.iter().any(|s| s == "--audio");
    let window_smoke = args.iter().any(|s| s == "--window-smoke");
    if args
        .iter()
        .any(|s| s != "--headless" && s != "--audio" && s != "--window-smoke" && s != "--audio-helper-session")
    {
        return Err("usage: catplay-desktop [--headless | --window-smoke] [--audio]".into());
    }
    if headless && (play_audio || window_smoke) {
        return Err("headless mode never opens audio devices".into());
    }
    if headless {
        let mut video = bootstrap::startup_step("create synthetic encoder", SyntheticVideo::new)?;
        let mut frames = 0;
        for _ in 0..30 {
            if bootstrap::shutdown_requested() {
                break;
            }
            if video.next_rgb()?.is_some() {
                frames += 1;
            }
        }
        if frames == 0 {
            return Err("no decoded frames".into());
        }
        println!("synthetic H.264 decoded {frames}/30 frames; no window/audio/radio");
        return Ok(());
    }

    let source = Arc::new(bootstrap::startup_step("create synthetic source", Synthetic::new)?);
    let limit = Some(Duration::from_secs(if window_smoke { 3 } else { 60 }));
    let stats = bootstrap::startup_step("run presentation", || {
        run_source_with_shutdown(
            source,
            "CatPlay synthetic desktop (Esc exits)",
            play_audio,
            limit,
            Some(shutdown.clone()),
        )
    })?;
    println!("Presented {} frames, {} native buffer submissions", stats.frames, stats.submissions);
    eprintln!("{}", bootstrap::shutdown_message(bootstrap::shutdown_requested()));
    bootstrap::mark_shutdown_complete();
    if window_smoke && (stats.frames == 0 || stats.submissions == 0) {
        return Err("window smoke presented no video".into());
    }
    Ok(())
}

fn main() {
    let result = run();
    bootstrap::mark_shutdown_complete();
    if let Err(err) = result {
        report_error(err.as_ref());
        std::process::exit(1);
    }
}
