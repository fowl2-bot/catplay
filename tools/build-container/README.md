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
The linux, xwin and msvc modes use sccache as RUSTC_WRAPPER with its cache in
the private cache directory (SCCACHE_DIR, default /cache/sccache, size limit
SCCACHE_CACHE_SIZE, default 10G). An explicit RUSTC_WRAPPER overrides the
default. The interactive shell does not set a wrapper.
Targets are separated by absolute project path and backend. Only the selected
checkout and private build caches are mounted; no host-wide home mount or
hardware devices. Run only trusted source code because it can modify its
checkout and the shared cache.

Cache locking is enforced inside the container backend so locks remain held for
the container lifetime even if the host Podman client is interrupted. MSVC and
init-msvc take an exclusive advisory flock on the mutable Wine prefix/MSVC
install for the whole container run. Xwin uses a separate independent exclusive
advisory flock on the Xwin SDK cache for the whole invocation: cargo-xwin
v0.24.2 can provision/repair the SDK and rewrites shared xwin/cmake toolchain
files on every build, so the safe fallback is to serialize Xwin invocations
rather than allow concurrent shared-cache writes. Linux needs no SDK lock. Shell
can mutate both caches and takes both locks for the whole container run in a
fixed order: MSVC/Wine lock, then Xwin lock. Lock files are advisory flocks in
the mounted catplay-build cache directory.

The checkout is mounted at /work. Linked Git worktrees may refer to Git
metadata outside the mount; use standalone clones if a build needs that
metadata. Native Windows hardware tests still require Windows.
