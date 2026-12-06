# ISSUE-380: selectable interface-scoped mDNS backends

Base: `58a13faf6d09c17e923c6205aab3747e89565685` (current `main`).
This change follows the shared interface/lifecycle plan in PR #4, revision 1
(`339c6aa9065f5d6a83de5fc9b7771abcd7dab933`). It does not claim live discovery,
real-network multicast, radio, hardware, or CarPlay interoperability evidence.

## Revision 2 review fixes

PR #32 revision 1 (`95e2e1faef4f6a873c08c33493d8f309de46067d`) received
request-changes for native DNSAPI ownership/lifetime defects. Revision 2:

- makes the worker's pending map the sole owner of each callback context and
  DNSAPI operation; callbacks borrow the context without `Arc::from_raw`, and
  terminal completion reclaims it exactly once;
- keeps boxed register/browse/resolve requests, cancel handles, UTF-16 query
  buffers, and registration instances alive until terminal completion, including
  successful asynchronous cancellation;
- drops that pending state (and calls `DnsServiceFreeInstance` through
  `OwnedInstance`) on synchronous start/cancel failures, and skips cancellation
  for already-terminal family handles;
- walks every browse result list and frees non-null `pQueryRecords` through
  `DnsFree(..., DnsFreeRecordList)`, the windows-sys form of the DNS-SD
  `DnsRecordListFree` contract;
- converts IPv4 DNSAPI values with explicit big-endian byte semantics and tests
  `127.0.0.1` and `192.168.13.42`;
- adapts the portable backend to the real `mdns-sd` 0.22.0 API, pins the daemon
  with ordered disable-all/enable-one selections, and validates resolved
  `ScopedIp` interface names/indices against the snapshot;
- adds synthetic multi-invocation browse ownership/terminal-reclaim coverage,
  scoped-interface admission coverage, and a reconcile fail-closed loop test;
- consolidates compatible duplicate lockfile entries so `--locked` resolves,
  without upgrading unrelated package versions.

## Selection and compatibility

`catplay_bonjour::BackendSelector` has three fail-closed values:

- `mdns-sd` — portable `mdns-sd` 0.22.0 backend; the selector default and the
  backend used by `Bonjour::new`.
- `native` — Windows DNS-SD (`DNSAPI`) through `windows-sys` 0.59.0.
- `raw` — the existing Linux `SO_BINDTODEVICE`/netlink implementation.

`Bonjour::with_iface` selects `raw` on Linux and `mdns-sd` on other
platforms by default. ISSUE-450 adds the optional process-level environment
variable `CATPLAY_BONJOUR_BACKEND=raw|mdns-sd|native` to this entry point.
Restart CatPlay to switch. This includes AirPlay advertisement, CarPlay
invitation/browsing and control-server callers of `with_iface`. Explicit
`Bonjour::with_backend` calls and the portable `Bonjour::new` constructor
remain independent of the variable. An invalid or unavailable override is
an error, not a fallback.

For a controlled Linux A/B test, use the same AP, Bluetooth backend, iPhone
and firmware in successive sessions, changing only `CATPLAY_BONJOUR_BACKEND`.
Compare mDNS query/response counters and TCP 5000 acceptance, then RTSP
setup and frames. The specialized raw CarPlay control encoder is unchanged,
so this is not a replacement of every discovery packet path.

Avahi and `mdns-sd` can share port 5353 when both permit reuse, but same-link
responders may compete for unicast replies (RFC 6762 section 15). Prefer
separate interface ownership: system mDNS on Ethernet, CatPlay on the AP.
The portable backend pins its selections to the chosen interface; that
does not automatically exclude Avahi from it. Leave the host daemon
unchanged during an initial test and record any coexistence effects.
No real-network coexistence or live iPhone result is established by this
offline change.
Unknown selector strings, native off Windows, raw off Linux, wildcard/empty
selectors, and a build without the default `mdns-sd` feature are errors; there
is no automatic cross-backend or cross-interface fallback.

Only one backend instance should own a given service/interface. The specialized
raw CarPlay control encoder (PTR/reverse PTR/SRV/TXT/AAAA/device-info/NSEC) is a
separate compatibility seam and is not replaced by either general DNS-SD API.

## Exact adapter and address policy

`InterfaceSnapshot` resolves an exact enumerated adapter name or permanent
Windows adapter id. Missing, duplicate/ambiguous, down, unindexed, and index-zero
adapters fail closed. IPv4 and IPv6 indices are recorded independently; a dual
stack request requires both families. Auto addresses come only from that
snapshot. Explicit registration addresses must belong to the selected adapter
and requested family. Link-local IPv6 `SocketAddr` values carry the enumerated
IPv6 interface index.

Both selectable backends reconcile the `if-addrs` snapshot every 10 seconds. An
adapter identity/index change disables the backend, cancels work, and emits
removals rather than silently following a different adapter. Auto-address
registrations are refreshed when the address set changes. Explicit addresses
that disappear also fail closed.

## Portable `mdns-sd`

The daemon and every `ServiceInfo` are pinned to the exact adapter before
registration/browsing. With `mdns-sd` 0.22.0 this uses ordered daemon selections
(disable `IfKind::All`, then enable the exact `IfKind::Name`) plus the per-service
interface selector. Resolved `ScopedIp` entries must report the snapshot's exact
interface name and per-family index; remote address values are not incorrectly
required to be local adapter addresses. Accepted metadata is filtered by the
requested address family, normalized deterministically, and scoped for
link-local IPv6. Browse and address-change/removal events feed the existing
`BonjourMeta` and live-cache contracts. The browser bridge holds only a weak
backend reference so it cannot keep its own daemon/sender alive in a cycle.

`mdns-sd` 0.22.0 has no `Drop` shutdown for `ServiceDaemon` and its daemon
thread holds an internal command sender, so dropping handles alone leaks the
thread and its IPv4/IPv6 sockets (issue #716). The portable backend therefore
shuts the daemon down explicitly and boundedly (2 s acknowledgement wait) when
the last backend owner drops, when reconcile failure disables the backend
(fail-closed, after graceful unregister/browse-stop), and when daemon
configuration partially fails. A daemon still shared via `with_bonjour` is not
disturbed until that last owner is gone. Verify on Windows with `netstat`
(count distinct `:5353` UDP bindings for the process; do not rely on
`Get-NetUDPEndpoint`, which collapses duplicates) across receiver reconnects:
the count must return to its pre-session baseline, with no live reconnect
required for the offline regression tests.

`mdns-sd` owns announcement refresh and TTL; the compatibility `reannounce`
hook validates the registration token but does not manufacture a goodbye/new
registration cycle.

## Native Windows DNS-SD

The native backend runs DNSAPI on a dedicated Windows message-pump thread.
Registration, browsing, and resolution use nonzero per-family interface indices.
Every Browse/Resolve callback is admitted only when the returned instance index
exactly matches the expected family's IFLIST entry and the expected family is
present. Results from another adapter or a disallowed family are dropped before
they reach `BonjourMeta`.

`DnsServiceConstructInstance`/`DnsServiceFreeInstance` own native metadata.
Because one instance has one IPv4 and one IPv6 slot, dual-stack registration
uses one scoped request per family. More than one same-family address is
rejected instead of silently discarding addresses.

DNSAPI receives a pointer to a worker-owned `Arc<CallbackContext>` allocation,
not a separately owned raw reference. The pending map keeps that allocation and
the operation's boxed request/cancel/query-name/instance storage alive through
every nonterminal callback. Only terminal completion or a synchronous API error
reclaims the pending operation. Browse result lists are freed on every callback.
Shutdown waits for pending terminal callbacks while continuing to pump messages.
DNS-SD owns refresh/TTL, so native `reannounce` is a validated no-op rather than
an invented raw-packet operation.

## Verification and remaining gates

Revision 1's reported `17 passed` came from a mutated, no-default-features source
mirror and is not accepted as evidence for the committed tree. Revision 2 was
verified in the real checkout against real crates. The configured shared offline
cache lacks the required `mdns-sd` 0.22.0 dependency set, so Cargo was allowed to
fetch crates from crates.io only into an isolated scratch home. The shared cache
under `/data/workspace/v851se-runtime-tooling` was not mutated.

Exact commands:

```sh
source /data/workspace/v851se-runtime-tooling/native-host-env.sh
export CARGO_HOME=/tmp/opencode/pr32fix-cargo
export CARGO_TARGET_DIR=/tmp/opencode/pr32fix-target
export CARGO_BUILD_JOBS=1

cargo test --locked -p catplay_bonjour --lib -- --skip test_wifi_register
# real-crate Linux: exit 0; 20 passed, 0 failed, 1 filtered out

cargo check --locked --target x86_64-pc-windows-gnu -p catplay_bonjour --tests
# real-crate Windows GNU cross-check: exit 0

cargo fmt -p catplay_bonjour -- --check
git diff --check
```

The Linux run includes the real `mdns-sd` 0.22.0 crate, the synthetic
`SO_BINDTODEVICE` loopback datagram, the existing loopback registration test, and
the raw encoder test. `test_wifi_register` remains filtered because it targets a
real `wlan0`. The Windows GNU command type-checks the native DNSAPI code and its
synthetic tests but does not execute them; it is not MSVC or runtime evidence.
No live discovery, registration, multicast, radio, hardware, or CarPlay
interoperability test was performed.

Remaining gates:

1. On jDev, run native Windows **MSVC** tests, including DNSAPI construct/free,
   callback cancellation/lifetime, browse record-list freeing, and IPv4/IPv6
   loopback scope tests. GNU cross-check is not MSVC or runtime evidence.
2. Separately authorize any live discovery/registration or multi-NIC isolation
   test. None was performed here.
