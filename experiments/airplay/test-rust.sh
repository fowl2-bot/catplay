#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
out="${AIRPLAY_TEST_OUT:-target/airplay}"
mkdir -p "$out"
rustc --edition 2024 -D warnings --test c2a/catplay_c2a/src/airplay/mod.rs -o "$out/ingress-tests"
"$out/ingress-tests"
rustc --edition 2024 -D warnings --crate-type lib c2a/catplay_c2a/src/airplay/mod.rs -o "$out/libairplay.rlib"
# Full integration via cargo test -p catplay_c2a --lib airplay
# requires the workspace dependency graph. No firmware build is invoked here.
