# Dongle concurrent sessions (#726)

2026-12-08; source baseline `c13c981b` (CatPlay), offline only. This extends
[receiver feasibility](CONCURRENT-RECEIVERS.md) to the embedded C2A relay;
not a claim that either stock dongle accepts two phones. No live radio,
firmware changes, credentials, or Windows encoder work. #816 / PR394 owns
strict enrolled-controller admission; #727 owns synthetic presentation and
input routing. Firmware encoder benchmarks are separate (#811/#813).

## Separate transport from presentation

One physical AP and one Bluetooth service registration can in principle
serve several peers, with independent AirPlay endpoints and clocks. This
is not the same as negotiating two downstream CarPlay sessions with a car.
The embedded `c2a/catplay_c2a/src/prod_gadget.rs` holds one `rx`, one `tx`,
one pending transmitter, one `last_tx` and one `manager_task`. A ready car
transmitter creates one `CarManager` and one receiver epoch; car revocation
invalidates the upstream receiver. `proxy_rpc/car_manager.rs` owns one
`iphone_peer`, feature set, downstream clock, mode arbiter and overlay.
`alt_screen_manager.rs` is an alternate screen of that phone, not evidence
that a second phone can be independently represented to the head unit.

Recommended first embedded milestone: two independently admitted upstream
sessions, one selected downstream owner. Keep a nonselected peer connected
only if its protocol state permits that; do not promise instant switching
or send false acknowledgments. Switch with explicit old-owner release,
new generation, correct codec configuration and IDR before display;
reset audio timeline, release touch contacts, and transfer mic focus.
A stale completion from either the prior car or phone epoch must be ignored.
Actual downstream renegotiation requirements remain unknown. Never simply
interleave encoded frames from the two phones. Split presentation on a
single ordinary car output requires composition or proven downstream
multi-display capabilities, not another USB gadget registration.

## Bluetooth, Wi-Fi and authentication

- `bluetooth/catplay_bt/src/backend.rs` has one kernel controller owner per
  adapter; `kernel/transport.rs` registers the fixed SDP/RFCOMM iAP channel.
  A second manager cannot bind it independently. However,
  `bluetooth/catplay_iap2_bt/src/linux.rs::iap_callback` already spawns one
  task per accepted socket, with an eight-permit kernel semaphore (BlueZ
  path does not use this semaphore). This is a software task limit, not
  evidence for eight simultaneous radio links. Its factory takes no peer
  argument and `last_connect` is a single shared slot. Therefore dispatch
  the accepted peer BEFORE constructing a per-peer session; move last
  connect into per-peer state and add per-peer live/duplicate guards. Reuse
  `peer_routes.rs` immutable exact-match lookup and revocation tests, now
  compiled only for Windows/tests. Do not replace the legacy factory on
  the existing single-phone path. Bound both backends in shared mode.
- `catplay_carplay_rx_gadget/src/shared_wireless.rs` already checks unique
  peers, ports, service labels, accessory/controller identities and pins
  enrollment; the module is Windows-only and intentionally lacks a live
  start API at this baseline. Generalize the transport seam rather than
  construct two `CarPlayWirelessGadget` owners. A Bluetooth MAC is a route,
  not cryptographic authorization: #816 must supply strict controller
  verification before any real shared listener becomes reachable.
- Keep one AP/SSID/DHCP service and one physical interface lifecycle. Two
  separate AP owners or changing the interface address would disrupt both.
  Radio/driver firmware association limit, negotiated PHY rate, retries,
  airtime and Bluetooth coexistence are unmeasured on both stock builds.
  Distinct TCP ports and DNS-SD labels are necessary but not proof that iOS
  will discover/select the intended listener; invitation targeting and
  actual phone behavior are separate gates. Unknown peers fail closed.
- `core/catplay_mfi/src/mfi_device_i2c.rs` locks the device over the whole
  challenge-response operation. One shared Arc can serialize transactions
  within a process, unlike independently opened handles; do not duplicate
  accessory identities or equate MFi proof with controller admission.
  Measure transaction queue latency and timeouts, and verify other backends
  independently. Serializing the chip is not proof of Apple protocol
  acceptance for concurrent sessions or entitlement reuse.

## Resource envelope (illustrative, not measured)

The firmware repo's `docs/DONGLE-VIDEO-CAPABILITIES-2026-12-08.md` documents
64 MiB V851SE DDR2 and a provisional 16 MiB CMA configuration, plus stock
software encoder dispatch on both dongle families. AX1800 installed RAM and
actual usable free memory should be measured, not inferred from a SoC name.
Do not add codec work here; encoded passthrough/switching is the baseline.

At an illustrative 8 Mbit/s per phone, two upstream video streams total
16 Mbit/s payload (~2 MB/s); one selected downstream stream adds 8 Mbit/s
(~1 MB/s) over USB. A 250 ms compressed backlog is 250 kB per phone (500 kB
for two), ignoring allocator, audio, control, retransmission and keyframe
bursts. Average-rate calculations do not bound instantaneous frame size.
Four NV12 surfaces per phone plus two output surfaces would cost 13.18 MiB
at 720p or 29.66 MiB at 1080p before alignment/references/runtime; this is
why decoded composition must not be the first dongle milestone.

`proxy_rpc/proxy_screen.rs::process_frame` sends to an unbounded channel
but waits for a consumed acknowledgement with a 500 ms timeout. This is
some per-producer backpressure, not an aggregate byte cap or permission to
queue indefinitely. `prod_gadget.rs` uses an unbounded control channel and
`car_manager.rs` has a `VecDeque` of control futures. Audit retained payloads
rather than replacing all channels indiscriminately. Introduce per-peer and
global byte/frame/time budgets with explicit overflow behavior; discard a
whole invalidated GOP and request a fresh IDR when safely possible, otherwise
close that peer only. Never block the selected peer's audio or control on
an inactive peer's media. No arbitrary P-frame drops and continuation of
an invalid decoder chain. Bound config/control events separately from video.

## Offline acceptance before physical access

1. Linux factory selection using synthetic peer A/B/unknown, duplicate
   connections, same numeric stream IDs, independent revocation, stale
   callback after registration replacement, total/per-peer admission limits.
   Existing single-peer tests must remain unchanged; use both kernel and
   BlueZ callback policy fixtures without activating a radio.
2. Two synthetic upstream producers with different clock offsets and
   distinct frame/config markers; one deliberately stalls or floods.
   Validate per-peer/global occupancy, bounded memory and latency for
   the selected peer, and correct IDR/config on switching. Explicitly test
   a frame larger than the nominal backlog budget. Test car disconnect
   revokes both, whereas phone disconnect revokes only its own generation.
3. Fake MFi device records overlapping requests and proves the transaction
   arbiter does not mix challenge/response pairs or hold media locks.
   Inject timeouts without affecting the other peer's media. Authentication
   correctness/negative crypto fixtures remain owned by #816.
4. On later authorized hardware tests, record baseline then one/two
   associations and streams (rates and bursts); measure MemAvailable,
   RSS/PSS, slab/socket memory, CPU, AP retries/link rate, USB throughput,
   per-peer queue age/high-water bytes, control RTT, stalls, reconnects.
   Compare selected-only, dual encoded intake, and switching. Avoid logging
   private device identifiers/keys. Abort and revert volatile changes on
   OOM/pressure, loss of control, or unexpected radio changes. Do not enable
   production shared mode until physical two-phone and head-unit tests pass.

## Next implementation slice

Extract Linux peer routing and bounded admission as a pure offline policy
first; keep shared registration disabled in production. Integrate with
#816's pinned session admission only after its exact revision lands. The
single downstream owner/epoch policy and bounded media tests can proceed
independently. No Windows encoding work is required for either slice.
