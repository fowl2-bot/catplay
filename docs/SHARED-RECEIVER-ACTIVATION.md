# Experimental shared receiver activation gates (#834)

This is an offline design and test contract, not a live activation API.
Normal single-phone startup is unchanged. No claim of two-phone support.

## Identity and routing

- Bluetooth peer address selects a routed iAP2 session; it is not the
  authenticated AirPlay controller identity. Both logical accessories may
  use the same physical Bluetooth adapter address.
- `CarPlaySessionIdentity` advertises the physical Bluetooth MAC in the
  iAP2 Bluetooth transport component. Its wireless transport component
  carries capabilities, and Wi-Fi configuration carries SSID/security/channel.
  This code does not establish a second AirPlay network device ID.
- `AirPlayReceiver::bonjour` publishes `deviceid` from the supplied
  network MAC; `respond_info` derives the same ID. Distinct instance labels,
  ports, serials and HomeKit UUIDs/keys are insufficient when device IDs
  collide. `CarPlayCtrlClient::connect` sends
  `AirPlay-Receiver-Device-ID` (not the port).
- The preflight therefore requires distinct caller-supplied device IDs.
  It does not generate MACs or prove that the network topology supports them.
  Do not assume an arbitrary virtual MAC on one interface is accepted by iOS.
- Strict PairVerify remains authoritative for per-phone session admission.
  Revocation is sticky per enrollment; a restored key does not revive
  a prepared route. Group ownership must drive its event sleeper/reconciler.

## Startup contract

1. Validate all peer bindings, enrollments, endpoint identities and scopes.
2. Bind each intended listener, then start each scoped advertisement.
3. Wait for every registration to report Active, using watch notifications and
   a bounded startup deadline, not periodic polling.
4. Only then start the single shared Bluetooth registration; recheck every
   advertisement after this asynchronous operation before reporting success.
5. On failure revoke routes first and undo all attempted operations in reverse
   order, including the failing operation. Dropping a cancelled startup must
   dispose of its owned resources; an actual backend needs cancellation tests.

The synthetic transaction exercises rollback, pending/failed registration,
missing status, timeout, dropped ownership and loss of readiness during
Bluetooth startup. The live backend is intentionally not connected yet.
Backend Active means its local registration contract succeeded (portable
mdns-sd enqueue acceptance; native first successful address-family callback),
not confirmed over-the-air discovery. After activation, advertisement/listener
failure and enrollment revocation must be reconciled without periodic polling.

## Physical acceptance before enabling

Use explicitly enrolled test phones and known-good, distinct network identities.
Verify both advertised device IDs, addresses and ports on the actual interface;
verify targeted invitations lead each phone to its intended listener and
cryptographic identity. Test concurrent reconnect, revocation, partial startup
failure and independent teardown. Record only endpoint metadata and outcomes,
not credentials, keys or personal payloads. If the physical topology cannot
support distinct device IDs, keep shared activation disabled; do not weaken
admission to compensate.
