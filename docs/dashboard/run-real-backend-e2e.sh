#!/usr/bin/env bash
# CI/developer-only host acceptance. Never accesses a dongle or public network.
set -euo pipefail
DASHBOARD="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$DASHBOARD/../.." && pwd)"
FIRMWARE_REPO="${CATPLAY_FIRMWARE_REPO:-/data/workspace/v851se-integration-20261121-reviewed}"
NATIVE_ENV="${CATPLAY_NATIVE_ENV:-/data/workspace/v851se-runtime-tooling/native-host-env.sh}"
BROWSER_ROOT="${CATPLAY_BROWSER_ROOT:-$ROOT/target/playwright-smoke}"
STAGING="$ROOT/target/host-backend-e2e"
mkdir -p "$STAGING"
# Lock the whole prepare/build/run sequence, not just each separate phase.
exec 9>"$STAGING/.run.lock"
if ! flock -n 9; then
  echo 'Another real backend acceptance run owns the staging directory.' >&2
  exit 2
fi
if [[ ! -f "$NATIVE_ENV" || ! -d "$FIRMWARE_REPO" ]]; then
  echo 'Missing native Rust build environment or firmware source; set CATPLAY_NATIVE_ENV/CATPLAY_FIRMWARE_REPO.' >&2
  exit 2
fi
if [[ ! -d "$BROWSER_ROOT/python/playwright" || ! -d "$BROWSER_ROOT/browsers" ]]; then
  echo 'Missing private Playwright browser runtime; set CATPLAY_BROWSER_ROOT.' >&2
  exit 2
fi
# These assets already exist in the owned checkout and are checked before
# copying into any backend test bundle. Does not generate or edit dist.
cd "$DASHBOARD"
NODE="$ROOT/target/toolchain/node-v22.21.1-linux-x64/bin/node"
if [[ -z "${CATPLAY_EMBEDDED_MANIFEST:-}" && -x "$NODE" ]]; then
  "$NODE" scripts/verify-dist.mjs
fi
listener_args=()
if [[ "${CATPLAY_PRODUCTION_LISTENER:-0}" == 1 ]]; then
  listener_args+=(--production-listener)
fi
if [[ -n "${CATPLAY_EMBEDDED_MANIFEST:-}" ]]; then
  listener_args+=(--embedded-manifest "$CATPLAY_EMBEDDED_MANIFEST")
fi
if [[ "${CATPLAY_LEGACY_BASELINE:-0}" == 1 ]]; then
  listener_args+=(--legacy-baseline)
fi
PYTHONDONTWRITEBYTECODE=1 python3 "$DASHBOARD/real-backend-e2e.py" "${listener_args[@]}" --prepare --firmware-repo "$FIRMWARE_REPO" --firmware-revision "${CATPLAY_FIRMWARE_REVISION:-HEAD}"
# Environment is a private sysroot, not an on-host package install.
# shellcheck disable=SC1090
source "$NATIVE_ENV"
export CARGO_TARGET_DIR="$STAGING/target" CARGO_BUILD_JOBS=1
cd "$STAGING/crate"
cargo test --offline --locked -j1 --lib web::host_e2e::serve_loopback_until_terminated --no-run
export PYTHONPATH="$BROWSER_ROOT/python${PYTHONPATH:+:$PYTHONPATH}"
export PLAYWRIGHT_BROWSERS_PATH="$BROWSER_ROOT/browsers"
export FONTCONFIG_FILE="$BROWSER_ROOT/fonts.conf"
export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:$BROWSER_ROOT/sysroot/usr/lib/x86_64-linux-gnu:$BROWSER_ROOT/sysroot/lib/x86_64-linux-gnu"
PYTHONDONTWRITEBYTECODE=1 python3 "$DASHBOARD/real-backend-e2e.py" --run
