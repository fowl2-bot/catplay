#!/usr/bin/env bash
# Canonical locked Linux receiver test entry point. Use the provisioned
# DawnHA native sysroot when present; ordinary Linux hosts use system deps.
set -e
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
host_env="${CATPLAY_NATIVE_HOST_ENV:-}"
if [[ -z "$host_env" && -r /data/workspace/v851se-runtime-tooling/native-host-env.sh ]]; then
    host_env=/data/workspace/v851se-runtime-tooling/native-host-env.sh
fi
if [[ -n "$host_env" ]]; then
    if [[ ! -r "$host_env" ]]; then
        printf 'Cannot read CATPLAY_NATIVE_HOST_ENV: %s\n' "$host_env" >&2
        exit 1
    fi
    # Honour a caller-supplied cache; otherwise reuse the provisioned cache.
    requested_target="${CARGO_TARGET_DIR:-}"
    printf 'Loading native host environment: %s\n' "$host_env" >&2
    source "$host_env"
    if [[ -n "$requested_target" ]]; then export CARGO_TARGET_DIR="$requested_target"; fi
fi
if [[ -z "${OPENSSL_DIR:-}" && -z "${OPENSSL_LIB_DIR:-}" && -z "${OPENSSL_INCLUDE_DIR:-}" ]]; then
    if ! "${PKG_CONFIG:-pkg-config}" --exists openssl; then
        printf '%s\n' 'OpenSSL development files unavailable. Use CATPLAY_NATIVE_HOST_ENV or install libssl-dev (Debian/Ubuntu) / openssl-devel (Fedora). See experiments/catplay_desktop_receiver/README.md.' >&2
        exit 1
    fi
    printf 'OpenSSL: %s\n' "$("${PKG_CONFIG:-pkg-config}" --modversion openssl)" >&2
fi
cd "$root"
exec cargo test --locked --offline --manifest-path experiments/catplay_desktop_receiver/Cargo.toml "$@"
