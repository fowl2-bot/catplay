#!/bin/sh
# Build the actual CarPlay library with the C2A authentication-skip feature
# enabled globally (the restricted decoder explicitly does not select it).
# Standalone workspace avoids resolving unrelated crate dev dependencies.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
PROBE="$ROOT/target/airplay-real-probe"
mkdir -p "$PROBE/src"
cat > "$PROBE/Cargo.toml" <<EOF
[package]
name = "airplay-real-probe"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
catplay_carplay = {path = "$ROOT/carplay/catplay_carplay", features=["screen_skip_poly_best_effort"]}
bytes = "1.11.0"
log = "0.4.27"
catplay_util = {path = "$ROOT/core/catplay_util"}
catplay_tokio = {path = "$ROOT/async/catplay_tokio"}
async-trait = "0.1"
catplay_hap = {path = "$ROOT/core/catplay_hap"}
uuid = "1"
tokio = {version = "1", features=["macros","rt","net","time","io-util"]}
EOF
cat > "$PROBE/src/lib.rs" <<EOF
#[path="$ROOT/c2a/catplay_c2a/src/airplay/mod.rs"]
pub mod airplay;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_adapter.rs"]
pub mod airplay_adapter;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_audio.rs"]
pub mod airplay_audio;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_audio_bridge.rs"]
pub mod airplay_audio_bridge;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_audio_output.rs"]
pub mod airplay_audio_output;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_authenticated.rs"]
pub mod airplay_authenticated;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_bridge.rs"]
pub mod airplay_bridge;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_owner_port.rs"]
pub mod airplay_owner_port;
pub use catplay_carplay::{carplay_rx,carplay_tx,clock,msg,rtsp_frame,screen};
#[path="$ROOT/carplay/catplay_carplay/src/carplay_rx/sink/session_guard.rs"]
mod session_guard;
#[path="$ROOT/carplay/catplay_carplay/src/carplay_tx/exclusive_screen.rs"]
mod exclusive_screen;
#[path="$ROOT/carplay/catplay_carplay/src/carplay_rx/sink/verified_mirror.rs"]
mod verified_mirror;
#[path="$ROOT/experiments/airplay/verified-rtsp-check.rs"]
mod verified_rtsp_check;
#[path="$ROOT/experiments/airplay/restricted-clock-check.rs"]
mod restricted_clock_check;
#[path="$ROOT/experiments/airplay/exclusive-rtsp-check.rs"]
mod exclusive_rtsp_check;
EOF
# Seed resolution from the main workspace lock. The isolated probe adds
# its own root package and does not rewrite the main lock.
if [ ! -f "$PROBE/Cargo.lock" ]; then cp "$ROOT/Cargo.lock" "$PROBE/Cargo.lock"; fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/airplay-cargo}"
exec cargo test --manifest-path "$PROBE/Cargo.toml" --offline --lib "$@"
