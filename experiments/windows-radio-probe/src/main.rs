use std::{env, fs, process};

use windows_radio_probe::{build_live_report, build_offline_report, report::render_markdown};

fn print_help() {
    eprintln!(
        "windows-radio-probe {}\n\n\
         Offline-first Windows Wi-Fi Direct legacy AP and Bluetooth Classic RFCOMM/SDP\n\
         capability probe for CatPlay feasibility.\n\n\
         USAGE:\n\
         \x20 windows-radio-probe [--live-probe] [--output <path>]\n\n\
         OPTIONS:\n\
         \x20 --live-probe    Explicit opt-in live checks on Windows. Performs read/create-only\n\
         \x20                 WinRT probes; does NOT start advertisement, pair, or advertise RFCOMM.\n\
         \x20 --output <path> Write markdown report to file (also prints to stdout).\n\
         \x20 --help          Show this help.\n\
         \x20 --version       Show version.\n\n\
         SAFETY:\n\
         \x20 Default mode is offline: no radio changes, no device access, no credentials.\n\
         \x20 Do not run --live-probe on machines where radio state changes are unacceptable.\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let mut live = false;
    let mut output: Option<String> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--live-probe" => live = true,
            "--output" => {
                let Some(path) = args.next() else {
                    eprintln!("error: --output requires a path");
                    process::exit(2);
                };
                output = Some(path);
            }
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--version" => {
                println!("{}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                print_help();
                process::exit(2);
            }
        }
    }

    let report = if live {
        eprintln!("live probe explicitly requested; running read/create-only checks");
        build_live_report()
    } else {
        build_offline_report()
    };

    let md = render_markdown(&report);
    print!("{md}");
    if let Some(path) = output {
        if let Err(e) = fs::write(&path, &md) {
            eprintln!("error: failed to write {}: {e}", path);
            process::exit(1);
        }
        eprintln!("report written to {path}");
    }
}
