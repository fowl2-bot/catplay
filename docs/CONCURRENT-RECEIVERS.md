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

## Offline validation

The added tests exercise overlapping local IDs, independent screen
generations and audio rings, decoder invalidation, revocation of one
receiver while the other remains active, and independently reserved
restricted AirPlay listener slots. No physical devices or radio activation.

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
