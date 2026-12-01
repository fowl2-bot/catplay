#!/bin/bash
set -euo pipefail
umask 077
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
bin="${HOME}/.local/bin"
mkdir -p "$bin"
# Build before replacing the executable; no SDK or cache in the context.
podman build -t localhost/catplay-build:1 -f "$here/Containerfile" "$here"
install -m 755 "$here/catplay-build" "$bin/catplay-build"
