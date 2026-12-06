#![cfg_attr(windows, windows_subsystem = "windows")]
//! Minimal Windows wireless CarPlay receiver with live desktop projection.
//!
//! Wires catplay_desktop_receiver::Desktop as the AirPlay sink/presentation
//! source, runs the presentation loop on the UI thread, and reconciles the
//! CarPlay wireless gadget on an owned worker thread. No live radio/device
//! validation is performed by this code itself; operator controls runtime.
//!
//! This GUI-subsystem binary is the default run target. The same Cargo build
//! also produces the console-subsystem `catplay-windows-receiver-cli`
//! companion from main_cli.rs with the identical receiver implementation.
include!("main_impl.rs");
