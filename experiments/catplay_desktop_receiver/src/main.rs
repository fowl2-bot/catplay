//! Actual receiver executable entrypoint for helper dispatch.
//! Must be invoked before normal radio/auth/bootstrap so elevated session-helper
//! audio can exec this binary and reach --audio-helper-session mode.
fn main() {
    #[cfg(all(target_os = "linux"))]
    {
        // Dispatch helper before any other initialization.
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|s| s == "--audio-helper-session") {
            // Delegate to catplay_desktop helper implementation.
            let code = catplay_desktop::audio_session::run_audio_helper_session_from_env();
            std::process::exit(code);
        }
    }

    eprintln!("catplay_desktop_receiver: no receiver runtime wired in this binary; helper dispatch is available via --audio-helper-session");
    std::process::exit(2);
}
