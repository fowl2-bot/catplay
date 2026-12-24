# Rebase rehearsal of `upstream-contrib/*` onto v0.40.0 (#1086)

Offline rehearsal. Nothing was published, pushed or submitted, no
`upstream-contrib/*` ref or main was changed, and no build ran.
Supersedes the base used in #1083 (`upstreaming/v0.38.0` = 526b90f0).

## Base

- `refs/research/upstream/catplay-v0.40.0` = `bcbc40e1d76dd493d4c9472a28f20911f4b95c46` (v0.40.0, "plist: switch CarPlay to the reflect codec").
- bcbc40e1 is an ancestor of main (07fa5b69, 806 commits ahead).

## Finding: the refs are already based on v0.40.0

`git merge-base bcbc40e1 upstream-contrib/<ref>` returns bcbc40e1 for all 19 refs.
Each ref is bcbc40e1 plus only its own commits, so a rebase onto bcbc40e1 is a
no-op and there is nothing to resolve. #1083 rebased the 23-commit stack
`f348f3d1..bcbc40e1` onto v0.38.0 (an older upstream base), which is a different
operation. No ref is an ancestor of v0.40.0 or of main, and none is patch-equivalent
to a main commit (`git cherry main <ref>` shows every commit as unmerged), so none was skipped as integrated.

## Per-ref result

Columns: ahead = commits over bcbc40e1; solo-v0.40 = `git merge-tree` of the ref onto bcbc40e1 (trivially clean);
combined = merged sequentially into one tree (`refs/rehearsal/1086/combined`, local only); on-main = `git merge-tree --write-tree main <ref>` (informational).

| ref | tip | ahead | crate | rebase onto v0.40.0 | combined | on-main |
|---|---|---|---|---|---|---|
| annexb | 292fff5f | 1 | c2a/catplay_fb | no-op (already based) | clean | conflict |
| audio-discontinuity-reset | 654dfc23 | 1 | carplay/catplay_audio | no-op (already based) | clean | conflict |
| bonjour-portable | ec358da2 | 3 | core/catplay_bonjour | no-op (already based) | clean | conflict |
| hap-aes-portable | 51b10c95 | 1 | core/catplay_hap | no-op (already based) | clean | conflict |
| hap-pairing-revocation | a83890a1 | 1 | core/catplay_hap | no-op (already based) | clean | conflict |
| hid-multi | 19ada07f | 3 | carplay/catplay_hid | no-op (already based) | clean | clean |
| iap2-client-shutdown | b60cde17 | 1 | async/catplay_iap2_client | no-op (already based) | clean | conflict |
| iap2-ident-retry | 757eaaed | 1 | async/catplay_iap2_client catplay_carplay_rx_gadget/src core/catplay_csm | no-op (already based) | clean | conflict |
| iap2-packet-length | 1a167600 | 1 | core/catplay_iap2_link | no-op (already based) | clean | conflict |
| iap2-transport-tests | 8e9f3943 | 1 | core/catplay_iap2_link | no-op (already based) | clean | clean |
| mfi | 3a64bfb7 | 1 | core/catplay_mfi | no-op (already based) | clean | clean |
| ncm-ntb | 9086e487 | 2 | usb/catplay_iap2_usb | no-op (already based) | clean | conflict |
| netif | 111e3282 | 2 | core/catplay_netif | no-op (already based) | clean | conflict |
| nv12-compose | 72aa1f2e | 2 | c2a/catplay_fb | no-op (already based) | clean | conflict |
| ring-portable | a280fbc3 | 1 | carplay/catplay_ring | no-op (already based) | clean | clean |
| tokio-tcp-portable | 99ce15da | 1 | async/catplay_tokio | no-op (already based) | clean | conflict |
| tracing-portable | 40a0e334 | 1 | core/catplay_tracing | no-op (already based) | clean | clean |
| udp-windows | 516cc515 | 1 | async/catplay_udp | no-op (already based) | clean | conflict |
| windows-dnssd | d1811a8f | 6 | core/catplay_bonjour | no-op (already based) | clean (stacked on bonjour-portable) | conflict |

## Commands

```
git merge-base bcbc40e1 <ref>; git rev-list --count bcbc40e1..<ref>
git cherry main <ref>
git merge-tree --write-tree --merge-base=bcbc40e1 <acc> <ref>      # sequential, 19 refs
git merge-tree --write-tree main <ref>
git grep -E '^(<<<<<<<|>>>>>>>) ' <tree>                           # no markers
```

## Findings

- All 19 refs merge into one tree without conflict; the final tree has no conflict markers.
  `windows-dnssd` contains the three `bonjour-portable` commits plus three of its own. Merging it with
  base bcbc40e1 after `bonjour-portable` gives false add/add conflicts in core/catplay_bonjour (5 files). With
  `--merge-base=upstream-contrib/bonjour-portable` it is clean. Publish them as a stack, not as independent branches.
- Against current main, 12 of 19 refs conflict. Main is 806 commits past v0.40.0, so these refs are meant for the
  upstream line, not for main. Clean on main: hid-multi, iap2-transport-tests, mfi, ring-portable, tracing-portable.
- Residual item from #1083 unchanged: iap2-ident-retry fix needs the iap2 owner's decision.

## Not run (blocker)

Crate-level build, tests and clippy were not run. Preconditions failed: `/data` had about 24 GiB free (policy needs
>= 30 GiB) at 90% used. No build tree was created, so no /tmp cleanup is needed. Per-ref test results for v0.40.0
therefore do not exist. They need free space (GC via the CoS run-gc or operator) and an Orch build lease, then
`cargo test -p <crate>` and `cargo clippy -p <crate>` per ref (private target dir). #1083's test results were on v0.38.0 and do not
transfer.

## Operator decisions remaining

1. Free /data to >= 30 GiB and authorize the build/test pass on the v0.40.0 refs (or accept #1083 results as sufficient).
2. Whether to publish the refs (unchanged; #1071 stays gated).
