//! Minimal receiver desktop smoke entrypoint.
//!
//! Wires the actual `catplay_desktop_receiver::Desktop` PresentationSource into
//! `catplay_desktop::presentation::run_source_with_shutdown` with bootstrap
//! signal handling and orderly teardown. No radio, authentication, network,
//! device, or live audio validation.

use catplay_desktop::bootstrap;
use catplay_desktop::presentation::run_source_with_shutdown;
use catplay_desktop_receiver::Desktop;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

fn report_error(err: &dyn Error) {
    eprintln!("catplay-receiver-smoke: {err}");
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
    let window_smoke = args.iter().any(|s| s == "--window-smoke");
    if args.iter().any(|s| s != "--window-smoke") {
        return Err("usage: catplay-receiver-smoke [--window-smoke]".into());
    }

    let desktop = Arc::new(Desktop::new());
    let limit = Some(Duration::from_secs(if window_smoke { 3 } else { 60 }));
    let stats = bootstrap::startup_step("run receiver presentation", || {
        run_source_with_shutdown(
            desktop.clone(),
            "CatPlay receiver desktop (Esc exits)",
            false,
            limit,
            Some(shutdown.clone()),
        )
    })?;

    println!(
        "Receiver presentation exited: {} frames, {} native buffer submissions",
        stats.frames, stats.submissions
    );
    eprintln!("{}", bootstrap::shutdown_message(bootstrap::shutdown_requested()));
    bootstrap::mark_shutdown_complete();
    // No live receiver feed in smoke mode; zero frames is expected without a
    // connected/active session. The lifecycle/teardown path is still exercised.
    let _ = (window_smoke, stats);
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
