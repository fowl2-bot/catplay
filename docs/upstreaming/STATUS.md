# CatPlay upstreaming status (offline snapshot)

Snapshot taken 2026-12-19 from Orch workspace `ws-2798-7c1ty1` (checkout
`chk-2766-e61pmg`), branch `orch/ws-2798-7c1ty1`, based on `main` =
`63562fc3dc5e182d006e4dafe88aecadb28e1928`. Tracking issue: Orch #1050.

Scope: offline preparation only. No shared-history rewrite, no upstream
push/submission, no hardware/live actions, no network fetch in this slice.

## Refs and exact SHAs (verified locally)

| ref | object | commit |
| --- | --- | --- |
| `refs/heads/main` | commit | `63562fc3dc5e182d006e4dafe88aecadb28e1928` |
| `upstreaming/v0.36.0` | commit | `8002187a10d76c108433983531c3213991e90ea8` |
| `upstreaming/v0.37.0` | commit | `ac385d9f8501a33876a6e298d8b4d7c3bffa9262` |
| `upstreaming/v0.38.0` | commit | `526b90f066196d43fb83dee5a8b8c8ebacded998` (tip) |
| `refs/research/upstream/catplay-v0.35.0` | tag `7ff35ac9` | `318bc03ca0b50ec3fd823e6b271fe816abe9e4b2` |
| `refs/research/upstream/catplay-v0.36.0` | tag `fe669bb4` | `df4719140de7b59a0071f5b9cd36188b07d34a58` |
| `refs/research/upstream/catplay-v0.37.0` | tag `52f4512f` | `ba5e8fc58922a7aac00273c1e5ec915afa4273e6` |
| upstream v0.38.0 = v0.39.0 | commit | `f348f3d1ef6976896cff1c09c80de96c2dcc1cbb` (merged in tip) |
| upstream v0.40.0 | commit | `bcbc40e1d76dd493d4c9472a28f20911f4b95c46` -- **ABSENT locally** |

## Verified facts

- `main` is an ancestor of `upstreaming/v0.38.0`; `git merge-tree --write-tree
  main upstreaming/v0.38.0` exits 0 with tree
  `2f5820faa56b4bb58f20b99c103d26659a686974` (= stack tip tree). Current `main`
  and the stack tip do not conflict.
- The only remote is `dawnha -> /data/workspace/git-remotes/catplay.git` (local
  hub). No `upstream` remote is configured.
- Research tags exist only for v0.35.0, v0.36.0 and v0.37.0. There are no
  `v0.38.0`/`v0.39.0`/`v0.40.0` tags or research refs.
- `f348f3d1` (v0.38.0 = v0.39.0) is the newest upstream object available
  locally; it is already merged at the stack tip.
- `bcbc40e1` (v0.40.0) is not reachable and has no local object:
  `git rev-parse --verify bcbc40e1^{commit}` fails. This slice does **not**
  fetch it.

## Gap / blocker

The next upstream delta (v0.38.0/v0.39.0 -> v0.40.0) cannot be inspected
offline. The last authoritative measurement of it was a read-only network probe
(issue #1050 comment #4886, base `8002187a`): 23 commits, 415 files,
+69,451/-41,385, 21 conflicts (18 content + 3 modify/delete). That count must be
recomputed against the current tip `526b90f0` before any replay. The expected
merge-base once v0.40.0 is pinned is `f348f3d1` (needs confirmation, since the
v0.40.0 ancestry is not verifiable offline).

## Modify/delete triage dossiers (local evidence; decision pending v0.40 objects)

All three paths have **identical blobs at `main` and at the stack tip**, so the
decision applies to the stack as-is. Upstream is reported (#4886 probe) to
delete all three in the v0.40.0 band.

1. `c2a/catplay_fb/src/h264.rs` -- local blob `914b6735`.
   Local-only growth: +2340 lines over 5 commits (`41926e05`, `c3b77f7b`,
   `428f307b`, `ab3270a5`, `8135275f`; PRs #811/#1041), 47 `#[test]`s,
   re-exported by `lib.rs` (`pub use h264::*`), x264/openh264 backends behind
   Cargo features (default includes `x264`). Upstream deletion is of a much
   smaller encoder API. Working assumption: keep local and adapt to the new
   intra-encoder contract; requires the upstream contract to decide.
2. `core/catplay_hap/src/ring_sha512.rs` -- local blob `7a6857f0`.
   Local diff (+23/-2, commit `41396e70`): stable `digest` imports plus a FIPS
   180-4 SHA-512("abc") split-update known-vector test
   (`sha512_known_vector_split_update`). Accepting upstream deletion is only
   safe if the replacement HAP path keeps equivalent SHA-512/HMAC vector
   coverage.
3. `core/catplay_hap/src/srp/allocated.rs` -- local blob `0dc28157`.
   Local diff (+3/-2, from the v0.35.0 merge `4c5268b9`, preserving #480):
   Windows always selects the Rust SRP backend even with `feature = "openssl"`
   (`not(all(feature = "openssl", not(windows)))` for `srp_crate`;
   `feature = "openssl", not(windows)` for `srp_openssl`). Accepting upstream
   deletion is only safe if the replacement SRP path keeps that Windows
   selection.

## Slice plan for the next increment

- **S0 (blocked on operator approval; network)** -- pin v0.40.0 objects into a
  research ref, touching no shared branch and pushing nothing:
  `git fetch <approved upstream/bundle> refs/tags/v0.40.0:refs/research/upstream/catplay-v0.40.0`
  then record `git rev-parse refs/research/upstream/catplay-v0.40.0^{}` (expect
  `bcbc40e1...`). If the operator prefers no hub mutation, pin in a scratch
  clone with `GIT_ALTERNATE_OBJECT_DIRECTORIES` pointing at the hub.
- **S1 (offline, after S0)** -- recompute the authoritative conflict set against
  the current tip:
  `git merge-tree --write-tree --name-only upstreaming/v0.38.0 refs/research/upstream/catplay-v0.40.0`
  and `git diff --stat f348f3d1 <v0.40 commit>`; diff the conflict list against
  the #4886 snapshot and record what the v0.37/v0.38 resolutions absorbed.
- **S2** -- decide the three modify/delete files first, with the dossiers above,
  and record keep-local / accept-deletion plus rationale in #1050 before code
  moves.
- **S3** -- replay v0.40.0 as small reviewed slices in disposable workspaces
  from `526b90f0`, split by subsystem: HAP cipher/SRP/storage; codecs
  (AAC/Opus, JPEG/intra H.264/YUV); fb/raster encoder API; plist/other. Each
  slice preserves local behavior and runs targeted offline `cargo test` for the
  affected crates only; no GitHub Actions.
- **S4** -- publish each slice as a named ref / draft PR with exact SHAs and
  test evidence. Keep `main` at `63562fc3`; never rewrite
  `upstreaming/v0.36.0`..`upstreaming/v0.38.0`.

Local-change scale to preserve while replaying (commits since v0.35.0
`318bc03c` on `main`): `core/catplay_hap` 7, `c2a/catplay_fb` 12,
`c2a/catplay_c2a` 103, `carplay/catplay_carplay` 100. Most-referenced local PRs
in those paths: #811, #629, #782, #993, #781, #720, #833, #827, #816, #805,
#726, #676, #641, #628, #480, #274, #1041.

## Hard gates (unchanged)

No shared history rewrite without explicit approval. No upstream
submission/push without explicit approval. No hardware/live device actions as
part of #1050. No GitHub Actions without explicit permission.
