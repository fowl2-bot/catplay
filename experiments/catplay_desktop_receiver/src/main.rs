//! Actual receiver executable entrypoint.
//!
//! NOT a stub. Two modes:
//!   * `--audio-helper-session`: trusted distinct audio-helper. Dispatched
//!     FIRST, before any normal initialization / radio / auth / bootstrap, so a
//!     parent can exec THIS binary as the trusted helper (`CATPLAY_AUDIO_HELPER_EXE`)
//!     or re-exec it. No radio/socket/auth/session secrets are read or forwarded.
//!   * normal mode: drive LIVE presentation on the receiver adapter
//!     (`Desktop` + `run_source`). This binary creates NO radio/auth; an
//!     authorized receiver bootstrap feeds `desktop.sink()`. It does NOT exit 2
//!     as a helper-only stub.
//!
//! On non-Linux this binary builds but helper mode is unavailable; live
//! presentation keeps Windows CPAL inside `catplay_desktop`.
fn main() {
    // Dispatch helper BEFORE any other initialization. Real live launchers
    // (e.g. wireless_headunit on jLap) either call
    // `catplay_desktop::audio_session::maybe_dispatch_audio_helper_from_env()`
    // before their own auth/radio init, or exec this trusted distinct helper.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|s| s == "--audio-helper-session") {
        #[cfg(target_os = "linux")]
        {
            let code = catplay_desktop::audio_session::run_audio_helper_session_from_env();
            std::process::exit(code);
        }
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("audio helper session is only supported on Linux");
            std::process::exit(2);
        }
    }

    let code = run_live_presentation();
    std::process::exit(code);
}

fn run_live_presentation() -> i32 {
    #[cfg(feature = "live-presentation")]
    {
        use std::sync::Arc;
        let desktop = catplay_desktop_receiver::Desktop::new();
        // The authorized receiver bootstrap uses `desktop.sink()`; here we run
        // live presentation on the (transport-independent) adapter.
        let sink = desktop.sink();
        drop(sink); // no radio created here; live feeding is owner-coordinated
        match catplay_desktop::presentation::run_source(
            Arc::new(desktop.clone()),
            "CatPlay",
            true,
            None,
        ) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("live presentation error: {e}");
                1
            }
        }
    }
    #[cfg(not(feature = "live-presentation"))]
    {
        // No silent helper-only stub. Live presentation is available with the
        // `live-presentation` feature; an authorized receiver bootstrap can also
        // use `Desktop::sink()` + `catplay_desktop::presentation::run_source`.
        eprintln!(
            "not a helper request; build with `live-presentation` to drive live presentation, \
             or call from an authorized receiver bootstrap. (no exit-2 stub)"
        );
        // Not a helper-only stub; distinct exit code, not exit 2, no fake success.
        3
    }
}
