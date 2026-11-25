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
EOF
cat > "$PROBE/src/lib.rs" <<EOF
#[path="$ROOT/c2a/catplay_c2a/src/airplay/mod.rs"]
pub mod airplay;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_adapter.rs"]
pub mod airplay_adapter;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_authenticated.rs"]
pub mod airplay_authenticated;
#[path="$ROOT/c2a/catplay_c2a/src/airplay_bridge.rs"]
pub mod airplay_bridge;
EOF
# Seed resolution from the main workspace lock. The isolated probe adds
# its own root package and does not rewrite the main lock.
if [ ! -f "$PROBE/Cargo.lock" ]; then cp "$ROOT/Cargo.lock" "$PROBE/Cargo.lock"; fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/airplay-cargo}"
exec cargo test --manifest-path "$PROBE/Cargo.toml" --offline --lib "$@"
