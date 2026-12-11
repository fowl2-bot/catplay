# Concurrent wireless CarPlay receivers (#726)

## Decision

Prefer independently owned logical receiver instances in one process. No IPC
or process-per-phone architecture is required by the receiver model. Do not
enable multiple real phones until transport isolation and actual acceptance
are demonstrated. This is a feasibility milestone, not live multi-phone support.

## Source audit

- `AirPlayServerShared` owns an Arc-backed lock per instance; its clones
  deliberately share a one-session reservation. Create a fresh instance per
  logical receiver, not per socket. `CarPlayWirelessGadget` owns transport
  lifecycle, sink factory, pairing store and peer admission.
- `Desktop` owns its session, screen, generation, audio queue, microphone
  lease and telemetry. Numeric generations/stream IDs can overlap across
  instances. Route events by receiver instance **and** local generation.
- Windows live startup currently constructs one Desktop, one gadget worker
  and one presentation. Keep process shutdown global but introduce
  receiver-local cancellation and lifecycle when adding a second receiver.
  The audio helper singleton and process-wide logging policy are not
  receiver identity; explicitly arbitrate audio and mic before enabling.
- **Concrete transport gap:** wireless gadget starts AirPlay using
  `SERVER_BIND_PORT` and the adapter MAC; simply constructing it twice on
  the same interface is not sufficient to isolate endpoints or discovery.
  Audit the advertised ID/port and iAP2 invitation against the actual bound
  address, then make scoped endpoint selection explicit.
- Windows RFCOMM creates a service provider and binds the service name
  derived from the protocol UUID. Two separate providers on the same radio
  may collide. Prefer one registration and dispatch accepted streams using
  the verified Bluetooth peer address; validate simultaneous peer handling
  before assuming two managers can independently register.
- Pairing storage must not be reused across unrelated logical identities.
  Do not clone MFi identities or change authentication semantics as a
  workaround. Verify supported authentication backend concurrency.

## Two-instance isolation audit

This is source evidence from an offline audit, not a live claim. It separates
state that is already per instance from process-global state that still needs
an explicit arbiter before a second phone is enabled. The embedded relay and
resource envelope are covered by
[DONGLE-CONCURRENT-SESSIONS.md](DONGLE-CONCURRENT-SESSIONS.md); the startup and
identity contract by
[SHARED-RECEIVER-ACTIVATION.md](SHARED-RECEIVER-ACTIVATION.md).

### Isolated by construction

| State | Ownership | Evidence |
| --- | --- | --- |
| AirPlay session lock and startup admission | one `AirPlayServerShared` per logical receiver; clones share one reservation | `shared_wireless.rs` creates a fresh shared value per spec; `session_guard.rs` covers restricted, legacy and startup-seal isolation |
| Wireless transport, pairing store, admission gate, last-connect cache path, endpoint | `CarPlayWirelessGadget` instance fields | `server_wireless.rs` |
| Per-phone enrollment snapshot and route | `PreparedReceiver` and `BluetoothPeerRoute` per peer | `shared_wireless.rs`; `bluetooth/catplay_iap2_bt/src/peer_routes.rs` |
| Session, screen, generation, audio queue, microphone lease, telemetry | `Desktop` instance | `experiments/catplay_desktop_receiver/src/lib.rs` |
| Pairing DB, Wi-Fi secret, last-connect cache, selected peer | one `WirelessIdentityPaths` directory per receiver | `wireless_identity.rs` |
| MFi signer handle | `MfiDeficeRef = Arc<dyn MfiDevice>`; shared clones serialize inside the device | `core/catplay_mfi/src/mfi_device.rs`, `mfi_device_i2c.rs` |

### Remaining process-global constraints

1. **Bluetooth adapter ownership.** `catplay_bt/src/backend.rs` keeps a
   process-wide `OWNERS` map and rejects a second kernel controller owner for
   the same adapter (`AlreadyExists`). `kernel/transport.rs` binds one SDP
   listener plus one RFCOMM listener on the adapter address and the fixed
   `IAP_CHANNEL` (19). Two gadgets or two `BluetoothManager`s therefore cannot
   independently own the same adapter. Use one shared Bluetooth registration
   with per-peer dispatch by the verified RFCOMM peer address, as
   `PreparedWirelessReceivers` already models. Windows RFCOMM providers also
   bind a service name derived from the protocol UUID, so same-radio
   collisions must be assumed until proven otherwise.
2. **Adapter address versus logical identity.** The iAP2 Bluetooth component
   carries the physical adapter MAC (`CarPlaySessionIdentity.bt_mac`), while
   the AirPlay/Bonjour device ID comes from the supplied network MAC
   (`AirPlayReceiver::bonjour`, `respond_info`). `CarPlayCtrlClient::connect`
   sends `AirPlay-Receiver-Device-ID` derived from that MAC, not the endpoint
   port. Distinct ports, service labels, serials and HomeKit UUIDs are
   insufficient when device IDs collide. `shared_activation::plan` only
   rejects duplicate/default caller-supplied IDs; it cannot synthesize MACs or
   prove iOS accepts several device IDs on one interface.
3. **Listener and advertisement allocation.** `AirPlayServer::bind` binds
   `iface:port` on Linux (`TcpServer::bind_iface`) and every local address on
   Windows, without wildcard or `SO_REUSEPORT` fallback for the ordinary
   receiver. `start_advertise` registers `_airplay._tcp` under the fixed
   `carplay.local.` service type with the instance label and port on the same
   interface. Endpoint uniqueness is enforced only inside one prepared group,
   so a process-level registry must reserve ports/labels before two groups
   bind. Unique endpoints are necessary but not sufficient for admission.
4. **Invitation targeting.** `CarPlayInviter` selects a phone from
   `_carplay-ctrl` advertisements. An unpinned inviter takes the first entry;
   a pinned one accepts only the exact peer and treats duplicate IDs as
   ambiguous. Every logical receiver must be pinned to its enrolled peer
   (`start_inviting_to`), otherwise two receivers can invite the same phone.
5. **MFi backend concurrency.** Sharing one `MfiDeficeRef` serializes calls in
   `MfiDeviceI2C`'s device/certificate mutexes: safe, but latency-coupled.
   Constructing two `MfiDeviceI2C` values opens `/dev/i2c-N` twice; the kernel
   serializes individual transfers per adapter, yet a multi-transfer
   certificate or challenge sequence can interleave across instances and each
   instance caches its own certificate. Prefer one signer per physical device.
   `MfiDeviceServer` is loopback-only, caps clients per server
   (`MAX_MFI_CLIENTS = 16`) and applies a 5 s client I/O timeout, so separate
   signer services also need distinct loopback endpoints. `MfiDeviceLocal` is
   immutable and safe to share.
6. **Audio helper and shutdown.** `audio_session::HELPER_SLOT` is a
   process-wide `AtomicBool`: at most one helper may be live or retiring. A
   second receiver's session output cannot start until the first is torn down;
   teardown is handed to a reaper thread that owns the slot and never blocks
   the caller. Process shutdown stays global. Receiver-local cancellation must
   stop only its own session output, but it cannot create a second helper
   slot. Two phones need one shared audio arbiter/helper or an explicit
   per-receiver slot redesign (not part of this slice).
7. **Microphone focus.** `Desktop` owns a `Weak<MicrophoneLease>` and
   `SplitMicFocus`, so it rejects a second mic stream within one receiver, but
   there is no process-wide microphone arbiter. Two `Desktop` instances can
   each create a lease and request the same OS input device; the OS may mix,
   reject, or hand one a broken stream. `revoke_ownership` revokes only that
   desktop's lease. Explicit mic focus/arbitration is required before enabling
   two phones; per-instance checks are not enough.
8. **Diagnostics.** `DesktopTelemetry`, the lab event ring and diagnostic
   lines are per instance, but stderr is shared and many lines carry only a
   session ID or no receiver ID. `DiagnosticLog::Rotating` names files
   `session(now_ms)-pid-sequence` with `create_new`; two instances created in
   the same millisecond in one process would collide and the second would
   fail. Keep diagnostics process-level (one sink and one log consumer) and
   add an explicit receiver/instance discriminator to emitted lines instead of
   instantiating independent rotating logs per receiver.
9. **Identity provisioning.** Each phone needs its own HomeKit store,
   controller enrollment, Wi-Fi passphrase and selected peer.
   `shared_wireless::prepare` rejects reused accessory IDs, controller IDs or
   keys, peers, ports, labels and serials. Never clone an MFi identity or copy
   a pairing store to manufacture a second receiver.
10. **Windows peer cache.** The gadget owns one `bt_last_connect` cache path
    and one `allowed_peer` slot. Two phones must not share them; use one
    gadget per peer or make both fields per-peer.

### Feasibility boundary

The receiver and session model supports independent logical receiver
instances in one process: session locks, pairing stores, endpoints, routes and
`Desktop` state are per instance, and offline tests already cover overlapping
numeric IDs, independent screens/audio rings, scoped revocation, routed
Bluetooth peers and startup rollback. `concurrent_desktops_isolate_video_queue_session_clock_and_input`
adds per-instance video queues and session clock origins. Touch and control
routing still lacks offline coverage because those paths need an attached
AirPlay handle, which the desktop unit tests do not construct.

Two real phones on one adapter are **not** enabled by that alone. They still
require one shared Bluetooth registration with per-peer dispatch, distinct
AirPlay device IDs that iOS actually accepts, an audio/mic focus arbiter, and
separate pairing/identity provisioning. Those are design and acceptance
gates, not evidence that the model is impossible. No multi-phone behavior is
enabled by default, and no radio activation, pairing or device test belongs in
this slice.

## Offline validation

The added tests exercise overlapping local IDs, independent screen
generations and audio rings, decoder invalidation, revocation of one
receiver while the other remains active, and independently reserved
restricted AirPlay listener slots. This slice adds:

- `wireless_identity::tests::independent_receiver_state_directories_do_not_share_credentials`:
  two logical receivers' pairing DB, Wi-Fi secret, selected peer and cache are
  separate; forget/reset of one never changes the other.
- `catplay_desktop_receiver::microphone_leases_are_receiver_scoped_without_process_wide_arbitration`:
  two `Desktop` instances can hold independent microphone leases and revoking
  one does not terminate the other, pinning the missing process-wide focus.

No physical devices or radio activation.

## Next gate

1. Audit actual listener binding, advertisement and peer-authenticated iAP2
   admission end to end. Define an explicit receiver registry keyed by
   verified peer and logical identity; never route by name or generation alone.
2. Prototype two isolated receiver sinks and one shared presentation/audio
   arbiter. Do not change the single-receiver default.
3. Use a controlled two-phone test with operator approval; verify both
   connect, frames and touch remain independent, disconnect/reconnect either
   phone, no cross-phone audio or microphone, no pairing ambiguity.
4. Only then unblock #727 dual-phone layout. A native dashboard alongside one
   phone (#733) is independent.


### Endpoint configuration (#770)

The wireless gadget accepts an immutable `AirPlayEndpoint` (nonzero port,
conservative ASCII DNS-SD instance label). Its default remains
`5000 / carplay`. Bind, Windows address drift detection, and the SRV
advertisement all use the configured port. The advertised service label is
separate from the physical adapter MAC, HomeKit identity and Bluetooth peer.
This is only an endpoint building block: a second listener on another port
does not by itself establish independent authenticated identities or admission.
No additional live endpoint is enabled by default.
