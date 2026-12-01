# CatPlay build container

Run Linux and Windows MSVC-targeted Rust builds on an x86-64 Linux host using
rootless Podman. No Windows VM, CI service or long-running container is required.

## Install or update

From the repository root, run:

    tools/build-container/install.sh

The image is tagged locally as `localhost/catplay-build:1`, and the launcher is
installed into `~/.local/bin`. On jLap this directory may need to be added to PATH.
The base image digest, Rust release, cargo-xwin release and msvc-wine revision
are pinned; Debian packages and downloaded MSVC minor releases can change.

## Build

Run from the root of a checkout containing Cargo.toml:

    ~/.local/bin/catplay-build linux build --release
    ~/.local/bin/catplay-build xwin build --release
    ~/.local/bin/catplay-build msvc build --release
    ~/.local/bin/catplay-build shell rustc -V

Both Windows backends target x86_64-pc-windows-msvc. Xwin uses Clang/LLVM;
MSVC uses Microsoft's actual compiler and linker under Wine.

Before using either Windows backend, review Microsoft's applicable licence
terms (see https://go.microsoft.com/fwlink/?LinkId=2086102 and the upstream
msvc-wine/cargo-xwin instructions), then explicitly run:

    ~/.local/bin/catplay-build init-msvc --accept-license

MSVC 17-series and Windows SDK 10.0.26100 are provisioned locally. The
proprietary compiler and SDK are not baked into the image or committed.
Xwin retrieves its own SDK layout; deduplication has not been validated.

Builds default to two jobs. Override with CARGO_BUILD_JOBS. Private caches
and outputs live under ${XDG_DATA_HOME:-$HOME/.local/share}/catplay-build.
Targets are separated by absolute project path and backend. Only the selected
checkout and private build caches are mounted; no host-wide home mount or
hardware devices. Run only trusted source code because it can modify its
checkout and the shared cache. The shell and MSVC invocations serialize
access to the Wine prefix.

The checkout is mounted at /work. Linked Git worktrees may refer to Git
metadata outside the mount; use standalone clones if a build needs that
metadata. Native Windows hardware tests still require Windows.
