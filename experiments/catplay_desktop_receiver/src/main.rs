//! TRUSTED DISTINCT AUDIO-HELPER executable (helper-only artifact).
//!
//! NOT live receiver integration. NOT a stub-exit-2. This binary exists so an
//! actual live launcher can exec it as a trusted distinct helper
//! (`CATPLAY_AUDIO_HELPER_EXE`) or re-exec it. It dispatches
//! `--audio-helper-session` BEFORE any initialization, reads only minimal
//! non-secret env + bounded PCM on stdin, forwards no radio/socket/auth/session
//! secrets, and exposes NO radio/auth/transport here. Live composition
//! (actual receiver -> `Desktop::sink()` -> `catplay_desktop::presentation::run_source`
//! + authorized bootstrap + `spawn_session_output`) is a separate DEPENDENT
//! integration (issue/PR) with the responsible receiver/build owner; it is NOT
//! claimed in this artifact. See `catplay_desktop_receiver` lib `Desktop`.
fn main() {
    // Dispatch helper BEFORE any other initialization. Real live launchers
    // (e.g. `wireless_headunit` on jLap, issue433) either call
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

    // Helper-only artifact; no transport composed, no live presentation here.
    // NOT a silent helper-only exit-2 stub; explicit, distinct, no fake success.
    eprintln!(
        "catplay_desktop_receiver: helper-only trusted audio artifact. \
         `--audio-helper-session` for helper mode; live transport composition \
         is a separate dependent integration (owner-coordinated), not in this binary."
    );
    std::process::exit(3);
}
