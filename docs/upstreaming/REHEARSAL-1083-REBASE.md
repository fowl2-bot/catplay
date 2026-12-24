# Rebase rehearsal of `upstream-contrib/*` onto upstreaming/v0.38.0 (#1083)

This was an offline rehearsal. Nothing was published or submitted, and no
existing `upstream-contrib/*` or upstream branch was changed. The rebased
branches are new `rehearsal/1083/*` branches in the internal repository
`/data/workspace/git-remotes/catplay.git`, which the Orch checkout for
workspace ws-3031-kjtf4h shares. Whether to publish them is the operator's
decision.

## Base

- New base: `upstreaming/v0.38.0` = `526b90f066196d43fb83dee5a8b8c8ebacded998`.
  This is the newest upstreaming base.
- Old fork point of the contribution refs: `f348f3d1`.
- All 19 refs share one 23-commit stack, `f348f3d1..bcbc40e1`. The
  ref-specific commits sit on top of that stack.
- Rebased stack: `rehearsal/1083/stack` = `b2e15b39`. It has 23 commits on
  the base: 21 rebased stack commits plus 2 rehearsal fix commits.

Method: the shared stack was rebased once. Each ref was then moved with
`git rebase --onto rehearsal/1083/stack bcbc40e1 upstream-contrib/<ref>`.
This resolves the stack conflicts once, not 19 times. No branch contains
conflict markers (`git grep '^(<<<<<<<|>>>>>>>) '` is empty on every
rehearsal ref).

## Stack resolution

| stack commit | resolution |
|---|---|
| d36ae773 c2a: encode rendered UI frames directly with the intra encoder | **Skipped.** The base already has DashboardH264Encoder, Cedrus V4L2 and Annex-B work, which this commit would replace. |
| ab7d334e fb: remove the unused H.264 encoder API and cache re-export | **Skipped.** The base uses the API this commit removes. |
| d94056b9 c2a: parse the firmware configuration with boml (now c662a44f) | Extended. The base adds `[headunit_video_profiles]`, so the boml parser now handles that table, with 3 new tests. |
| bcbc40e1 plist: switch CarPlay to the reflect codec (now f0d9a118) | Added the base's `RequestViewArea` arms. Kept the `serde` dependency in catplay_carplay, because the base's audio pipeline profiling snapshots still derive serde. |
| 3f631df7 (new) | catplay_audio: added the missing `Dispatch::Native` arm in `reset_after_discontinuity` (fixes E0004). catplay_cache: the base's `keyframe_cache_file.rs` tests used catplay_fb's `H264EncoderBackend` and `keyframe_cache_encoder_config`, which catplay_cache cannot depend on. They now use a local `encoder_config(backend, fps)` helper that builds the same `"<backend>-carplay-v1:fps=<n>"` string. |
| b2e15b39 (new) | Refreshed 7 catplay_intra decoded-PNG snapshots. The base lockfile resolves openh264 0.9.9 because experiments/catplay_desktop pins `=0.9.9`, and its YUV-to-RGB conversion differs from 0.9.3. Per-channel delta: max 10, mean 1.39. The `.snap` metadata is unchanged. Pinning 0.9.3 is impossible because of that pin. |

The base's `core/catplay_bonjour/src/{native.rs,native_policy.rs}` remain
in the tree on every rehearsal ref. On `bonjour-portable`, `lib.rs` does not
declare them, so they are not compiled. On `windows-dnssd`, `lib.rs`
declares `mod native` under `cfg(target_os = "windows")` and
`mod native_policy` under `cfg(any(target_os = "windows", test))`, and
`bonjour.rs` uses them on Windows. This matches the original
`windows-dnssd` ref.

## Results per ref

Tests: `cargo test --offline --no-fail-fast -j2` on the crates each ref
touches. Clippy: `cargo clippy --offline --no-deps --all-targets
--keep-going -j2`. Counts are passed/failed. Unless noted, every failure
is one of the environment or base failures listed under the table.

| ref | original SHA | rebased SHA | conflicts | tests (crates) | residual risk |
|---|---|---|---|---|---|
| annexb | 292fff5f | b2e15b39 (= stack) | The tip is already in the base as 81a60c02 (#811), and annexb.rs is identical. The pick was empty and dropped. | covered by the stack run (`c2a/catplay_fb/src/annexb.rs` is in catplay_fb) | none; nothing left to submit |
| audio-discontinuity-reset | 654dfc23 | 6a794ed3 | aac_encoder.rs, opus_encoder.rs and audio_encoder_dispatch.rs conflicted with the base's simpler reset (8ffaa315). Took the ref side, which is a superset. | 22/0 (catplay_audio); clippy clean | low |
| bonjour-portable | ec358da2 | edc5ec84 | add/add conflicts on 8 files in catplay_bonjour. Took the ref side, as in #1064 (526b83e9). | 26/1 (catplay_bonjour), failure is `test_wifi_register`; clippy clean | the base's native.rs and native_policy.rs remain but are not compiled |
| hap-aes-portable | 51b10c95 | 32ad8635 | Cargo.toml comment and feature lines: kept the base tokio and vendored-openssl features. Bench: took the ref side. | 96/8 (catplay_hap), failures are AF_ALG; clippy clean | AF_ALG path untested here |
| hap-pairing-revocation | a83890a1 | 9fc9ddd8 | Only rustfmt differences. Kept the base's `#[derive(Clone)]`, removed base tests that the ref duplicates, and kept `dropped_store_revokes_subscribers`. | 97/8 (catplay_hap), failures are AF_ALG; clippy clean | the feature is already in the base, so the ref is mostly formatting and tests |
| hid-multi | 19ada07f | ad8611c9 | add/add on media_transport.rs and touch_multi.rs. Took the ref side and removed a duplicate `mod touch_multi` left by the auto-merge. | 11/0 (catplay_hid); clippy clean | low |
| iap2-client-shutdown | b60cde17 | dfa8fc48 | 3 hunks in async_client_piped.rs. Took the ref side and kept the base-only additions (`into_shutdown_stream`, unix gating). | 6/0 (catplay_iap2_client); clippy clean | low |
| iap2-ident-retry | 757eaaed | 2e28b27d | 17 hunks in session_helper.rs, iap2_ext.rs and iap2_session.rs. Took the ref side and kept the base's handshake tracing. **Semantic conflict** with base test #988, fixed by rehearsal commit 2e28b27d (see below). | 95/0 (catplay_iap2_client, catplay_carplay_rx_gadget, catplay_csm); clippy clean | **medium**: the fix changes behavior and needs owner review |
| iap2-packet-length | 1a167600 | 817d9f35 | 3 hunks in packet_coder.rs. Took the ref's `Packet::size` check and tests. The base's overlength test was replaced by the ref's equivalent; the base-only reconnect test was kept. | 45/0 (catplay_iap2_link); clippy `never_loop` error, also present at the base | the base clippy error blocks `-D warnings` |
| iap2-transport-tests | 8e9f3943 | 60388fef | Textually clean. Semantic E0428: the base already had two of the ref's tests. Dropped the base copies, which were identical or a subset. | 45/0 (catplay_iap2_link); clippy `never_loop`, also present at the base | low |
| mfi | 3a64bfb7 | 6ebaf251 | mfi_client.rs and mfi_server.rs conflicted with #1064 (2db88692). Took the ref side. | 18/0 (catplay_mfi); clippy clean | low |
| ncm-ntb | 9086e487 | 7296e3a9 | add/add on the tests/ncm_ntb_model files, against #780. Took the ref side; the change is test-only. | 21/0 (catplay_iap2_usb); clippy clean | low |
| netif | 111e3282 | c1dd1c98 | add/add on adapter.rs, lib.rs, linux.rs and windows.rs, against #1064. Took the ref side. | 9/0 (catplay_netif); clippy clean | Windows path not built |
| nv12-compose | 72aa1f2e | c26746ba | Textually clean. The base already has the first commit as #873, so it was dropped. The polish commit keeps the base's `pub mod nv12_composition`, adds the re-export, and renames `Nv12Layout` to `Nv12RegionLayout` in benchmarks/nv12_compose.rs. | 98/0 (catplay_fb); clippy clean | low; the bench was compiled standalone only |
| ring-portable | a280fbc3 | b2e15b39 (= stack) | Already in the base (cfg(unix) gating). The pick was empty and dropped. | 53/0 (catplay_ring, run separately at b2e15b39); clippy clean | none; nothing left to submit |
| tokio-tcp-portable | 99ce15da | 6639df44 | A blank-line hunk only. | 8/0 (catplay_tokio); clippy clean | non-Linux path not built |
| tracing-portable | 40a0e334 | 514ef4f4 | lowprio_queue.rs conflicted with #1064. Took the ref side. | 8/0 (catplay_tracing); clippy clean | non-Linux path not built |
| udp-windows | 516cc515 | ff82c2ff | 16 hunks, mostly rustfmt width, plus the ref's icmp test and fallback. Took the ref side. | 14/0 (catplay_udp); clippy clean | Windows path not built |
| windows-dnssd | d1811a8f | adc2d46f | The same 8 bonjour add/add conflicts as bonjour-portable, then native.rs and native_policy.rs. Took the ref side; the crate equals the original ref. | 31/1 (catplay_bonjour), failure is `test_wifi_register`; clippy clean | Windows path not built |

Whole-stack and base runs:

| run | passed | failed | clippy errors |
|---|---|---|---|
| base 526b90f0, 7 crates | 786 | 8 (AF_ALG) | 0 |
| base 526b90f0, comparison crates (bonjour, iap2_link, rx_gadget, iap2_client, csm) | 167 | 1 (`test_wifi_register`) | `never_loop` in catplay_iap2_link |
| stack b2e15b39, 16 stack crates | 1069 | 8 (AF_ALG) | 0 |

### Environment and base failures

These failures are not caused by the rebase.

- `catplay_hap::aes::ctr_kernel::tests::*` (8 tests): `AF_ALG ctr(aes) init
  failed: Sys(13)`, which is EACCES from the sandbox. They fail the same way
  at the base.
- `catplay_bonjour::bonjour::tests::test_wifi_register`: needs `wlan0`. It
  fails the same way at the base.
- `clippy::never_loop` at `core/catplay_iap2_link/src/packet_coder.rs:58`:
  present at the base.
- The `catplay_carplay_tx_gadget` e2e test does not compile (E0432
  `catplay_iap2_usb::gadget`) at the base or the stack. Out of scope.

## iap2-ident-retry semantic conflict

Base #988 (0a5c94ff) added
`identification_retries_once_per_start_and_preserves_unrejected_fields`.
That test expects a second `StartIdentification` followed by a second
rejection of `name` to send one more retry. The ref's `handle_id` returns
"Host rejected identification parameters we did not send" when
`strip_rejected` changes nothing. Because the session kept the
already-stripped id, the second rejection hit that guard.

Rehearsal commit 2e28b27d makes `CarPlayServerSession::respond` rebuild
`self.id` from `self.identity` on every `StartIdentification`. Each start
now sends the full identity, and the retry budget applies per start. The
ref's guard is unchanged: `handle_id` returns an error only when
`strip_rejected` leaves the tracked identity unchanged, for example when
the host rejects a field the current id no longer contains. It does not
check every rejected field against what was sent. The #988 test and the
ref's tests pass unchanged.

This is a behavior change: a fresh identification round re-offers fields
that the host rejected in an earlier round. The iap2 owner should accept
it before publication, or choose to change the #988 test instead.

## Environment

- Builds ran offline in a private target directory with `nice` and `-j2`,
  under lease `host:ws392-local-build`, while #991 had no active build.
- Native libraries were copied into a private workspace `native/` directory
  and exposed through PKG_CONFIG_PATH, LD_LIBRARY_PATH, LIBRARY_PATH, CPATH
  and LIBCLANG_PATH. The host was not changed. Sources:
  - The ws-514 sysroot: x264, yuv, dbus headers, opus, alsa, turbojpeg and
    libclang 14.
  - v851se-runtime-tooling: libdbus-1.so.3 and libjpeg.so.62.
- No hardware, device, GitHub Actions or paid model was used.

## Not done

- Nothing was pushed to a fork or upstream, and nothing was published.
- Windows and macOS targets were not built.
