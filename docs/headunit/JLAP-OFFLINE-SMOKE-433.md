# jLap offline smoke validation (issue #433)

Date: 2026-12-16
Executor: `t3:orch-dispatch-120d30e59c504e294c743bc6c546c95c4ab03d5dcbae9fd26b0a6cc5946a0a7c-thread`
Orch workspace: `ws-2337-erygqb`, checkout `chk-2314-57v7cm`, branch `orch/ws-2337-erygqb`
Host reservation: `host:jlap-build` manual lease `L-3154-c7xhb5` (acquired for this run, released after it); the checkout lease `L-3153-c3yq6t` was held by the same operations and is released when the workspace is dropped

This is an offline validation pass. No radio, Bluetooth, WLAN, USB, dongle, MFi,
or network configuration was changed, no global package was installed, and no
MFi secret or bond material was read or exported. Live receiver work remains
behind the separate gate in [WIRELESS-LAB.md](WIRELESS-LAB.md).

## Exact source

- CatPlay `main` tip at claim time: `665627d7a278b4b1b90744844232be1eb62dbb2d`
  ("Merge PR #676: fix(desktop): wire held Tab repeat and test the repeat filter (#470)").
- Transferred as `git archive` with sha256
  `fcee028f023c590924b597fd9cbb25006b7c4b8075565e8e5fa377ad0b981738`;
  the checksum was compared on jLap before extraction. It is reproducible from the
  source commit with `git archive 665627d7 | sha256sum`.
- Isolated copy on jLap: `/home/fowl/orch-433/source` (no `.git`, no existing checkout reused).

## Hosts and toolchains

| | Local dev shell | jLap |
|---|---|---|
| OS / kernel | Linux `local-dev-shell-mcp` 6.18.58-haos, x86_64 | Ubuntu 26.04.1 LTS, Linux 7.0.0-48-generic, x86_64 |
| CPU / RAM | 4 vCPU / 7.6 GiB | 4 cores / 7.6 GiB |
| cargo / rustc | 1.100.1 / 1.100.1 | system `/usr/bin`: 1.93.1 / 1.93.1; preinstalled rustup toolchains 1.94.0 and 1.100.0 |
| C compiler | sysroot wrapper (clang 19.1.7) via `native-host-env.sh` | `cc` (Ubuntu 15.2.0) |
| OpenSSL | 3.0.22 (private native sysroot) | 3.5.5 (system `pkg-config`) |

Host facts below are reproduced by the read-only environment probe in the appendix.
The local desktop tests used `/data/workspace/v851se-runtime-tooling/native-host-env.sh`.
On jLap, the system 1.93.1 toolchain is below the workspace MSRV, so all jLap builds
after the first probe used the preinstalled, read-only rustup toolchain
`1.100.0-x86_64-unknown-linux-gnu` via an explicit `PATH` entry. Its absolute cargo path
was `/home/fowl/.rustup/toolchains/1.100.0-x86_64-unknown-linux-gnu/bin/cargo`.

### Isolation

- `CARGO_HOME=/home/fowl/orch-433/cargo-home` (fresh; `cargo fetch --locked` downloaded all
  registry and git dependencies into it).
- `CARGO_TARGET_DIR=/home/fowl/orch-433/target` and `/home/fowl/orch-433/target-desktop`.
- jLap's `~/.rustup` toolchains were used read-only (only their binaries were executed);
  its `~/.cargo` registry was not used. Nothing was installed into either, and no host
  package was changed.
- Dependency fetch used the network (crates.io and the GitHub `libc` git patch); no
  network configuration was changed.
- Build logs: `/home/fowl/orch-433/logs/` on jLap, mirrored by the durable Orch operation
  receipts below.

## Results

Durable jLap operation receipts (readable with `orch op inspect <id>`):
`op-13989-dzseyw` (synthetic suite, system 1.93.1),
`op-13990-7mpqr4` (first feasibility probe, system 1.93.1),
`op-13991-34d2kn` (desktop tests + workspace check, 1.100.0),
`op-13993-t9vszx` (wireless_headunit check/test/build, 1.100.0).

| Check | Local dev shell | jLap |
|---|---|---|
| `cargo test -p catplay_bonjour -p catplay_udp -p catplay_netif` | bonjour 29 passed, 1 failed, 1 ignored; udp 13 passed; netif 8 passed | identical: bonjour 29/1/1; udp 13; netif 8 |
| `scripts/test-desktop-receiver.sh` (`experiments/catplay_desktop_receiver`) | 75 library tests passed; 8/8 stability harness passed | 75 passed; 8/8 passed |
| `cargo check --workspace --locked --keep-going` | not run locally | 27 catplay crates reached `Checking` (4 more compiled); 2 build-script failures (below) |
| `cargo check -p catplay_carplay_rx_gadget --example wireless_headunit` | not run locally | exit 0 |
| `cargo test -p catplay_carplay_rx_gadget --example wireless_headunit` | not run locally | 5/5 loopback signer policy tests passed |
| `cargo build -p catplay_carplay_rx_gadget --example wireless_headunit` | not run locally | exit 0, 215,887,896-byte x86-64 ELF |

### Single failing test

`catplay_bonjour::bonjour::tests::test_wifi_register` fails on both hosts with
`MulticastUnstable { iface: "wlan0", family: Ipv6, ... "interface wlan0 has no IPv4 or IPv6-link-local address yet" }`.
The test hardcodes interface `wlan0`; jLap's WLAN is `wlp2s0`, and the dev shell has no
usable `wlan0` either. This is an environment assumption in the test, not a source
regression; it is a candidate follow-up (skip or select an existing wireless interface).

### Workspace check failures

`catplay_fb` (via `catplay_c2a`, which enables its default features) requires system
development packages that are not installed on jLap:

- `turbojpeg-sys v1.1.1`: `libturbojpeg >= 3.0` not found by `pkg-config`.
- `x264-sys v0.2.3`: `x264 >= 0.147` not found by `pkg-config`.

Both are host package dependencies; installing them was outside this issue's
"no global packages" scope. The desktop receiver and `wireless_headunit` do not need them.

### First jLap probe with the system toolchain

With `/usr/bin/cargo` 1.93.1, both the desktop manifest and the workspace check stop at
`error: rustc 1.93.1 is not supported by the following package: catplay_reflect@0.1.0 requires rustc 1.94`
(`core/catplay_reflect/Cargo.toml` sets `rust-version = "1.94"`). The preinstalled 1.100.0
toolchain removes the blocker without any installation.

## Dependencies for the wireless receiver build on jLap

1. Rust toolchain >= 1.94 (workspace MSRV; jLap has 1.94.0 and 1.100.0 via rustup, while
   the default `/usr/bin` toolchain is 1.93.1).
2. OpenSSL development files - already present (3.5.5).
3. For the full workspace including `catplay_c2a`: `libturbojpeg >= 3.0` and
   `x264 >= 0.147` development packages - absent (not required by `wireless_headunit`).
4. Not exercised here: Bluetooth controller, AP-capable WLAN, an approved MFi backend,
   and an iPhone. Those remain behind the live gate in [WIRELESS-LAB.md](WIRELESS-LAB.md).

## Not validated

- Any live radio, Bluetooth, WLAN AP, USB gadget, dongle, or MFi authentication path.
- iPhone/CarPlay interoperability and real audio/video/input on jLap.
- The full workspace link (blocked by the two missing system libraries above).

## Appendix: read-only environment probe

Run on 2026-12-16 without configuration changes (trimmed to the relevant lines).

jLap via `ssh jlap-build` (`hostname; uname -a; lsb_release -ds; nproc; free -h;
pkg-config --modversion openssl; ~/.cargo/bin/rustup toolchain list; /usr/bin/cargo --version;
/usr/bin/rustc --version; <toolchain>/bin/cargo --version; <toolchain>/bin/rustc --version;
ip -br link; df -h /home/fowl`):

```text
hostname: jLap
uname: Linux jLap 7.0.0-48-generic #48-Ubuntu SMP PREEMPT_DYNAMIC Wed Dec  2 13:12:37 UTC 2026 x86_64 GNU/Linux
lsb_release: Ubuntu 26.04.1 LTS
nproc: 4
memory: 7.6Gi total
openssl (pkg-config): 3.5.5
rustup toolchains:
  1.94.0-x86_64-unknown-linux-gnu (active, default)
  1.100.0-x86_64-unknown-linux-gnu
system /usr/bin: cargo 1.93.1 / rustc 1.93.1
1.100.0: cargo 1.100.0 / rustc 1.100.0
1.94.0: cargo 1.94.0 / rustc 1.94.0
interfaces: lo, eno1 UP, wlp2s0 DOWN, tailscale0, enx0256851e0001 UP (USB Ethernet)
disk: /dev/sda2 238G, 29G available
```

Local dev shell (`hostname; uname -a; nproc; free -h; cargo --version; rustc --version;
source native-host-env.sh; pkg-config --modversion openssl; $CC --version | head -1`):

```text
hostname: local-dev-shell-mcp
uname: Linux local-dev-shell-mcp 6.18.58-haos #1 SMP PREEMPT_DYNAMIC Tue Oct 27 13:21:12 UTC 2026 x86_64 GNU/Linux
nproc: 4
memory: 7.6Gi total
cargo: 1.100.1
rustc: 1.100.1
openssl (native sysroot): 3.0.22
cc wrapper: clang 19.1.7 (zig bootstrap)
```

