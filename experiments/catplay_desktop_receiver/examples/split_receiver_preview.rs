//! Actual receiver split window driven by two offline protocol fixtures.
//! No physical device, radio, speaker or microphone access.
#[allow(dead_code)]
#[path = "../tests/support/mod.rs"]
mod support;

use bytes::BytesMut;
use catplay_carplay::{
    msg::Command,
    rtsp_frame::{HttpStatus, RtspResponse},
    video::{EncodedVideoFrame, Pts},
};
use catplay_desktop::{
    settings::DesktopSettings,
    software::{HEIGHT, SyntheticEncoder, WIDTH},
    split::{Layout, Pane},
    split_window::Backend,
    worker::{SupervisedWorker, spawn_supervised_worker},
};
use catplay_desktop_receiver::{
    Desktop,
    split_binding::{SplitBinding, run_native},
};
use futures::executor::block_on;
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use support::{Harness, split_annex_b_for_airplay};

struct Source {
    worker: Option<SupervisedWorker>,
}
impl Source {
    fn start(pane: Pane, desktop: Desktop) -> Result<Self, Box<dyn Error>> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = spawn_supervised_worker(&format!("offline-{pane:?}"), stop, move || {
            let mut h = Harness::attach(desktop);
            h.advertise_info();
            let mut encoder = SyntheticEncoder::new().map_err(|e| e.to_string())?;
            if pane == Pane::B {
                for _ in 0..6 {
                    encoder.next_packet(1, 1).map_err(|e| e.to_string())?;
                }
            }
            encoder.request_keyframe();
            let first = encoder
                .next_packet(1, 1)
                .map_err(|e| e.to_string())?
                .ok_or("no first access unit")?;
            let (cfg, slice, key) = split_annex_b_for_airplay(&first.annex_b);
            if !key || cfg.is_empty() {
                return Err("first access unit is not a configured IDR".into());
            }
            let mut screen = h.open_screen(WIDTH as u32, HEIGHT as u32, cfg);
            let mut first_slice = Some(slice);
            let period = Duration::from_millis(if pane == Pane::A { 33 } else { 50 });
            let mut force_keyframe = false;
            while !worker_stop.load(Ordering::Acquire) {
                let now = Instant::now();
                // Drain the simulated local RTSP sink and supply responses;
                // neither pending responses nor command futures grow forever.
                for req in h.rtsp_drain.drain() {
                    match Command::deserialize(&req.payload).map_err(|e| format!("{e:?}"))? {
                        Command::ForceKeyFrame(_) => force_keyframe = true,
                        Command::HidSendReport(report) => println!("{pane:?} HID {:?}", report.hid_report.as_ref()),
                        _ => {}
                    }
                    h.rtsp_drain
                        .feed(RtspResponse::new(req.cseq, HttpStatus::Ok));
                }
                while let Ok(Some(_future)) = h.task_rx.try_next() {}
                let data = if let Some(slice) = first_slice.take() {
                    slice
                } else {
                    if force_keyframe {
                        encoder.request_keyframe();
                        force_keyframe = false;
                    }
                    let Some(packet) = encoder.next_packet(1, 1).map_err(|e| e.to_string())? else {
                        continue;
                    };
                    split_annex_b_for_airplay(&packet.annex_b).1
                };
                block_on(screen.process_frame(EncodedVideoFrame {
                    pts: Pts(now),
                    width: WIDTH as u32,
                    height: HEIGHT as u32,
                    data: BytesMut::from(data.as_slice()),
                    config: None,
                    nal_offsets: None,
                    is_keyframe: None,
                    header_buf: BytesMut::new(),
                    chacha_tag_buf: BytesMut::new(),
                }))
                .map_err(|e| format!("{e:?}"))?;
                thread::sleep(period.saturating_sub(now.elapsed()));
            }
            Ok(())
        })?;
        Ok(Self { worker: Some(worker) })
    }
    /// True once the producer body has exited. Before `finish()` requests
    /// shutdown the body loop can only exit by returning an error (or a
    /// panic captured by the supervisor), so this names a failed pane
    /// immediately instead of letting the smoke time out generically.
    /// The peer producer is unaffected. The outcome detail is still
    /// reported by `finish` joining the worker.
    fn exited(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| w.shutdown_requested())
    }
    fn finish(&mut self) -> Result<(), String> {
        if let Some(worker) = self.worker.take() {
            worker.request_shutdown();
            worker.join_bounded_default().into_result()
        } else {
            Ok(())
        }
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            eprintln!("{e}");
        }
    }
}
fn headless(binding: &mut SplitBinding, sources: [&Source; 2]) -> Result<(), Box<dyn Error>> {
    let mut out = vec![0; 400 * 240];
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        for (pane, source) in [Pane::A, Pane::B].into_iter().zip(sources.iter()) {
            if source.exited() {
                return Err(format!(
                    "{pane:?} offline producer exited before both panes presented"
                )
                .into());
            }
        }
        Backend::poll(binding);
        let sessions = Backend::compose(binding, Layout::SideBySide, (400, 240), &mut out);
        if sessions.iter().all(Option::is_some)
            && sessions
                .into_iter()
                .flatten()
                .all(|s| Backend::current(binding, s))
        {
            assert!(
                out.chunks_exact(400)
                    .any(|r| r[..200].iter().any(|p| *p != 0))
            );
            assert!(
                out.chunks_exact(400)
                    .any(|r| r[200..].iter().any(|p| *p != 0))
            );
            println!("actual receiver backend: both decoded panes current");
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(format!(
                "actual receiver split smoke timed out (pane errors: A={:?}, B={:?})",
                binding.pane_error(Pane::A),
                binding.pane_error(Pane::B)
            )
            .into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}
fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !matches!(args.as_slice(), [] | [_])
        || args
            .first()
            .is_some_and(|s| s != "--headless" && s != "--smoke")
    {
        return Err("usage: split_receiver_preview [--headless | --smoke]".into());
    }
    let a = Desktop::from_launch_settings(&DesktopSettings::default(), false)?;
    let mut b_settings = DesktopSettings::default();
    b_settings.display_width = 960;
    b_settings.display_height = 576;
    let b = Desktop::from_launch_settings(&b_settings, false)?;
    let mut binding = SplitBinding::default();
    binding.bind(Pane::A, a.clone())?;
    binding.bind(Pane::B, b.clone())?;
    let mut a_source = Source::start(Pane::A, a)?;
    let mut b_source = Source::start(Pane::B, b)?;
    let result = if args.first().is_some_and(|s| s == "--headless") {
        headless(&mut binding, [&a_source, &b_source])
    } else {
        run_native(&mut binding, args.first().is_some_and(|s| s == "--smoke"))
    };
    binding.cancel_input();
    let a_result = a_source.finish();
    let b_result = b_source.finish();
    result?;
    a_result?;
    b_result?;
    Ok(())
}
