# ISSUE-338: Windows portability — first source boundary

28 November 2026. Offline only. Base `9d1d4a8` (headless wireless receiver). Recovered the three uncommitted portability edits from parent `work/headunit-emulator` at `3158e4d`, applying their diff to this leased checkout without modifying the parent. Refined Linux-only I2C and tracing platform guards and made the hardware diagnostic binary explicitly fail on unsupported platforms. No radio, phone, authentication hardware, credentials, or Windows service changes.

## Actual evidence

On DawnHA, using existing Rust 1.100.0, installed `x86_64-pc-windows-gnu` target and the existing offline registry:

```sh
source /data/workspace/v851se-runtime-tooling/native-host-env.sh
export CARGO_BUILD_JOBS=1
export CARGO_TARGET_DIR="$PWD/target/issue338"
cargo check --locked --offline --target x86_64-pc-windows-gnu -p catplay_async -p catplay_mfi -p catplay_tracing
cargo test --locked --offline -p catplay_async -p catplay_mfi -p catplay_tracing --lib
```

First shared-target attempt timed out waiting for another build; independent target avoided the lock. Initial private cold compile timed out; resumed with incremental objects. Initial recovered patch compiled the three libraries, but failed on the unconditional `MfiDeviceI2C` import in the diagnostic binary. The final focused Windows GNU check exited 0 (all three packages, including the CLI). Linux tests exited 0: 21 async, 9 MFi (local fake/loopback backends), 8 tracing; **38 total**, no failures. Linux I2C backend and existing priority/name syscalls retained. On Windows, Unix async FD module and Linux I2C are unavailable, tracing's Linux-specific scheduling/name actions are skipped, and the diagnostic CLI returns a non-success exit explicitly rather than pretend hardware support. The existing portable MFi library is not expanded or modified to add new authentication behavior. Windows runtime, MSVC, full receiver link and Linux full-receiver regression not claimed. Cargo manifests emit unused dependency warnings on the Windows target.

## Prioritized dependency map and next gates

`cargo tree --locked --offline --target x86_64-pc-windows-gnu -p catplay_carplay_rx_gadget --depth 2` confirms the following paths (not merely speculation from workspace members):

1. **Transport first:** receiver -> `catplay_carplay` -> `catplay_tokio` -> `catplay_udp`. Actual independent command `cargo check --locked --offline --target x86_64-pc-windows-gnu -p catplay_udp` exits 101: unresolved `std::os::fd`, `tokio::io::unix`, `libc::iovec/mmsghdr/msghdr/sendmmsg`, `recvmmsg`, `MSG_DONTWAIT`, and POSIX sockaddr types. `udp_helper_task.rs`, `udp_multimsg.rs`, `udp_sockaddr.rs` are exact blockers. Retain Linux batching and add a non-Unix datagram implementation using Tokio/socket2, with identical datagram size, peer address, readiness, backpressure and shutdown semantics; prove loopback behavior before integrating. `catplay_tokio/src/tcp/tcp_bind.rs` separately uses raw POSIX FDs and interface-bound sockets; implement an explicit Windows interface-address binding strategy without a wildcard fallback that could broaden access.
2. **Discovery and link readiness:** direct `catplay_bonjour` plus transitively through `catplay_carplay`. `raw/mdns_announcer.rs` uses POSIX sockets, `SO_BINDTODEVICE` and interface indices; `raw/mdns_backend.rs` uses Linux `AF_NETLINK`, `NETLINK_ROUTE`, `RTMGRP_*`, raw fd reads. Separate multicast interface selection and link-change notifications from DNS packet processing. Preserve interface-scoped advertisement and cleanup; test synthetic link changes/multicast loopback, then verify native Windows interface selection in a separately authorized test.
3. **Detach USB/NCM from wireless:** receiver directly depends on `catplay_iap2_usb_host` (no Rust use in receiver checkout), `catplay_iap2_usb`, plus optional USB gadget. The nonoptional USB crate still supplies `NcmHelper`/`GadgetError` to `server_wireless.rs` and pulls rusb/libusb; Linux NCM uses `/proc/sys/net/ipv6`, `SIOCGIFHWADDR`, `SIOCGIFFLAGS`, multicast probes. Extract a narrowly scoped network readiness abstraction; keep Linux NCM/USB path and its existing features, remove unnecessary direct host dependency only after feature/dependency closure test. Do not implement a fake always-ready Windows adapter. Full USB feature must stay Linux-capable.
4. **Bluetooth:** direct `catplay_iap2_bt` -> `catplay_bt` -> D-Bus/BlueZ (dbus stdfd, dbus-tokio, dbus-crossroads) and Linux HCI raw fd/socket. Coordinate native Windows radio/profile/stream ownership with the existing Windows radio investigation, and the independent ISSUE-372 Linux kernel Bluetooth backend; do not edit those files or equate platform Bluetooth enumeration with a working CarPlay profile.
5. **Native dependencies and platform acceptance:** after the Rust transport/discovery graph builds, inspect `catplay_audio`, HAP build dependencies and USB/native libraries under actual Windows MSVC toolchain, then integrate headless receiver with ISSUE-373 synthetic desktop sink. Require native Windows check/link, synthetic regression and independently authorized radio/hardware gates separately. GNU cross-check alone is not MSVC or runtime evidence.

The first patch is intentionally restricted to platform-safe shared core source. It identifies concrete outstanding transport compiler failures rather than claiming a working full Windows receiver. No dependencies or lockfile were changed. Keep Linux and existing authorized remote-backend semantics intact.

## Building the AirPlay crate with vendored native dependencies

The opt-in `vendored-native` feature builds OpenSSL and Opus from the
upstream sources carried by their Rust dependencies. It keeps the existing
OpenSSL pairing/AES implementation and audio codecs enabled. The default
build still looks up its native libraries as before. FDK-AAC and Ring
continue to compile their own native sources.

For a Linux-to-Windows GNU check, put an x86-64 MinGW-w64 C/C++ toolchain and
CMake on `PATH`, and make the Rust Windows GNU target available in the
selected toolchain. Vendored OpenSSL also needs Perl and Make.

The locked `fdk-aac-sys` 0.5.0 release still contains duplicate MinGW
overloads. Copy its crate sources to a private directory and apply
[FDK-AAC's upstream fix](https://github.com/mstorsjo/fdk-aac/commit/1a9100c1b74e7300cfc76bf3f42912f4d4ac91c7)
inside the copy's `aac` directory. Set `fdk_override` to the absolute path of
the copied crate (the directory with `Cargo.toml`). Use a Cargo path override
to keep this patch local to the MinGW check.

```sh
CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
  cargo --config "paths = [\"$fdk_override\"]" check --locked \
    -p catplay_carplay --lib --target x86_64-pc-windows-gnu --features vendored-native
```

For Windows MSVC, use a Visual Studio developer shell with the Windows SDK,
CMake, and the OpenSSL build prerequisites for MSVC. Use the same Cargo
command with `--target x86_64-pc-windows-msvc` and omit the MinGW linker
setting and path override. Alternatively, omit `vendored-native` and supply matching target
OpenSSL and Opus libraries. A Cargo check verifies compilation. Windows
linking, Opus DLL deployment when linked dynamically, and the Bluetooth
receiver require separate verification.
