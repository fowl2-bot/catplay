# CatPlay protocol conformance audit (receiver/transmitter)

Issue: #630 · Repo: `catplay` · Audit date: 2026-12-06
Pinned commit: `1f0f14e872671ab8c453f5437beb0671a6ef184f`
Commit date: 2026-12-06 01:56:09 +1100 (`fix(desktop): forward mouse wheel to CarPlay rotate control`)

Research-only. No product source was changed. No hardware, iPhone, car, MFi
credential, or paid service was used. This report is intentionally written so
that every claim carries an evidence class and an exact source path.

## 1. Scope and method

Scope is the whole Cargo workspace at the pinned commit
(`Cargo.toml`, 32 members), including:

- `core/catplay_csm`, `core/catplay_lingo`, `core/catplay_iap2_link`,
  `core/catplay_hap`, `core/catplay_mfi`, `carplay/catplay_fairplay`
- `carplay/catplay_carplay`, `carplay/catplay_hid`, `carplay/catplay_audio`
- `catplay_carplay_rx_gadget` (CarPlay head-unit/accessory role toward iPhone)
- `catplay_carplay_tx_gadget` (CarPlay transmitter/iPhone role toward car)
- `c2a/catplay_c2a` (Carplay2Air bridge), `usb/*`, `bluetooth/*`, `async/*`

`experiments/*` are excluded from the workspace (`Cargo.toml:3-4`); they were
only consulted where they document protocol behavior. `vendor/fdk-aac-sys` and
third-party asm under `core/catplay_hap/asm` were inspected for provenance, not
audited as CatPlay protocol code.

Method: static source audit, message/command inventories, public-reference
comparison, and the offline tests that this host can build. No packet capture
was replayed; no live peer was available.

### Evidence classes used below

| Tag | Meaning |
| --- | --- |
| **[A]** | Authoritative public Apple material (WWDC sessions, developer docs) |
| **[T]** | Observed traffic/logs, repo tests/artifacts, or public capture write-ups |
| **[H]** | Reverse-engineering hypothesis or decompilation-derived analysis |
| **[U]** | Unofficial AirPlay specification (public, explicitly incomplete RE) |
| **[P]** | Public peer-reviewed/academic analysis |
| **[M]** | Licensed MFi/CarPlay spec material — unavailable here, not verified |

**[M] matters:** the MFi/CarPlay Accessory Interface Specification is licensed
and was not consulted. Apple's public WWDC material describes architecture and
intent, not byte-level message layouts. Byte-level claims therefore come from
the public RE sources tagged [H]/[U]/[T], not from an authoritative spec.
Generated-table facts are Apple-internal-derived (see §9) and are kept
separate from public RE evidence.

## 2. Public references used

1. [A] Apple WWDC16-722/723 *Developing CarPlay Systems*; WWDC17-717
   *Developing Wireless CarPlay Systems*; WWDC23-10150 *Optimize CarPlay for
   vehicle systems*; WWDC24-10111 *Meet the next generation of CarPlay
   architecture*; <https://developer.apple.com/carplay/>.
   Used for: iAP2 carries vehicle sensor/audio/telephony/turn-by-turn data;
   location data is requested by the phone; instrument-cluster/HUD are
   secondary displays; `changeModes`/`modesChanged` resource model; map zoom on
   the cluster; vehicle state-of-charge messages.
2. [H] `lvalen91/carplayd` docs, especially `APPLE_BEHAVIORAL_REFERENCE.md` and
   `23_APPLE_AUTHORITATIVE_SPEC.md`. Public RE of Apple's Xcode CarPlay
   Simulator (first-party accessory reference) and its
   `iap2messages-internal.i2mspecarchive` (144 messages, direction oracle),
   `VDCSchema-External.json`, and 10 vehicle YAML profiles. Used for iAP2
   direction/surface cross-check, display-panel/view-area model, HID taxonomy,
   vehicle-data planes, and `IdentificationRejected` retry behavior.
3. [H] `lvalen91/carlink_linux` `docs/CARPLAY_CAPABILITIES.md` (SDK/iOS
   decompilation-derived capability map: `viewAreas`, `altScreen`, `uiContext`,
   `cornerMasks`, `focusTransfer`, `enhancedSiri`, HEVC, `updateDisplayPanels`,
   `updateViewArea`, screen opcodes).
4. [H] `lvalen91/ocbm` `docs/carplay/03_SDK_GROUND_TRUTH.md` (SDK ground truth
   for live `/command` operations and display/HID/VDC mapping).
5. [H] `harman-f/mhi2_altscreen_carplay` view-area research (declared view-area
   presets selected by `updateViewArea`; safe area is not mutated in place).
6. [H] `Vizualyse/idrive-apps` `re/STATUS.md` (altScreen SETUP, `forceKeyFrame`
   must name the display UUID, viewAreas records required).
7. [U] Unofficial AirPlay spec <https://openairplay.github.io/airplay-spec/>
   (endpoint list, feature-bit table, screen-mirroring framing). Explicitly
   reverse-engineered and incomplete.
8. [P] Won et al., *CarPlay at Risk: Unveiling Security Threats of Third-Party
   Infotainment Adapters*, USENIX VehicleSec 2025 (USB role switch, iAP2
   session establishment, NCM).
9. [H] `iamr0s/carvex-android` (GPL-3.0 Android CarPlay implementation).
   Studied as an independent implementation; **no code was copied**.

## 3. Executive summary

CatPlay is not a thin demo: the pinned tree defines 144 iAP2 messages, 338
legacy-lingo commands across 15 lingos, and a working AirPlay RTSP
receiver/transmitter with HAP pairing, FairPlay, MFi-SAP, RTP audio/video,
main-screen and alt-screen streams.

The conformance gaps are concentrated in the *edges* of the protocol surface:

- Only 46 of the 144 generated iAP2 messages are referenced anywhere outside
  `catplay_csm` (43 by cast/send/PACKET_ID). Route guidance, vehicle status,
  media library, OOB Bluetooth pairing, HID/iAP channel and most assistive
  messages are defined but unused.
- Only 2 controller features (`altScreen`, `viewAreas`) are proxied from car to
  iPhone, although the code names many more.
- Display panel geometry, live `updateViewArea`/`updateDisplayPanels`, vehicle
  data/VDC, and GNSS are absent or only partially wired.
- The normal CarPlay audio path does not consume stream/feedback timestamps;
  `POST /feedback` is unprocessed.
- The CarPlay receiver still permits pairing-setup downgrade: with
  `ALLOW_PAIR_SETUP_DOWNGRADE = true`, unpaired clients can reach `/info` and
  `/command` handlers.

## 4. Inventory (static, pinned commit)

| Surface | Count | Evidence |
| --- | --- | --- |
| iAP2 `packet_type!` messages | 144 | `core/catplay_csm/src/msg/iap2.rs` |
| iAP2 group types / enums | 54 / 57 | same file |
| iAP2 messages referenced outside `catplay_csm` | 46 (43 strongly) | static name search over all non-vendor `*.rs` |
| Legacy lingo commands (`iap1!`) | 338 | `core/catplay_lingo/src/lingos/lingo_0x0.rs` … `0xe.rs` |
| AirPlay `CommandType` variants | 14 | `carplay/catplay_carplay/src/msg/commands/command_types.rs` |
| AirPlay command variants explicitly listed as not implemented | 10 | comments at `command_types.rs:26-35` |
| `ControllerFeature` variants named | 14 + `Invalid` | `carplay/catplay_carplay/src/msg/enums.rs:48-72` |
| Controller features actually proxied | 2 | `c2a/catplay_c2a/src/proxy_rpc/car_manager.rs:1356-1366` |

The 10 command names present only as comments/TODO structs are
`updateVehicleInformation`, `flushAudio`, `performHapticFeedback`, `hidSetReport`,
`updateDisplayPanels`, `updateVocoderInfo`, `updateViewArea`, `changeUIContext`,
`uiAppearanceUpdate`, `mapAppearanceUpdate` (`command_types.rs:23-35`).
`CommandUpdateVehicleInformation`, `CommandFlushAudio` and
`CommandPerformHapticFeedback` have empty/partial structs
(`command_structs.rs:124-145`) but are not part of `Command` dispatch.

## 5. Area findings

### 5.1 iAP2 IDs, types and direction

**What exists**

- Link layer: header magic `0xFF5A`, 9-byte header with checksum, `SYN/ACK/EAK/
  RST/SLP` control bits, LSP negotiation fields with documented valid ranges,
  control/file-transfer/external-accessory session types
  (`core/catplay_iap2_link/src/header.rs`, `link_control.rs`,
  `payload/lsp_payload.rs`). Retransmission/ACK logic is implemented and its
  tests pass (44 tests, see §8).
- Message definitions: 144 messages generated from
  `iap2messages-internal.i2mspecarchive` with a recorded SHA-256
  (`core/catplay_csm/src/msg/iap2.rs:1-4`). Key IDs used at runtime include
  `0x1D00/01/02/03` identification, `0xAA00..AA06` MFi auth,
  `0x5702/5703` Wi-Fi configuration, `0x4300/4301` CarPlay availability/start,
  `0x4E01..4E0E` device info/time/UUID/wireless/transport, and `0x4E09` etc.
- Direction is expressed manually as `wants_tx`/`wants_rx` lists in the rx
  gadget (`catplay_carplay_rx_gadget/src/iap2_session.rs:282-343`).

**Verified gaps**

- **Direction metadata is discarded.** The generator parses Apple's `source`
  field but marks it unused (`core/catplay_csm/examples/schemagen.rs:41`
  `source: i64` under `#[allow(unused)]`), and the generated Rust contains no
  direction information. The public carplayd analysis documents that this
  field is the direction oracle (0 accessory → param 6, 1 device → param 7)
  [H]. CatPlay therefore re-derives direction by hand and can drift.
- **IdentificationRejected is fatal.** `async/catplay_iap2_client/src/tokio/
  session_helper.rs:109-112` logs the rejection and returns an error. Apple's
  reference accessory performs one parameter-strip retry: it removes the
  rejected parameter IDs and re-sends identification, failing only on the
  second rejection [H]. This is a compatibility gap for cars/phones that
  reject an optional identification parameter.
- **Narrow subscriptions.** The rx gadget subscribes only to Now Playing,
  device information/UUID, call state, list updates, optional location, and
  optional Wi-Fi information. Power messages are declared in the USB
  identification wish-list (`iap2_session.rs:299-311`) but the sends are
  commented out (`:456-486`), the external-accessory session is disabled with
  `false` (`:330-337`), `DeviceTimeUpdate` is disabled
  (`catplay_carplay_tx_gadget/src/carplay_client_session.rs:780`), and
  transport identifiers are hard-coded placeholders with TODOs
  (`carplay_client_session.rs:767-774`).
- **Most of the defined surface is unused.** 98 of 144 messages have no
  reference outside the generated crate, including `StartVehicleStatusUpdates`,
  `VehicleStatusUpdate`, `StartRouteGuidanceUpdates`, `RouteGuidanceUpdate`,
  `StartMediaLibraryInformation`, `StartHID`/`DeviceHIDReport`,
  `RequestWiFiInformation`, OOB pairing, and assistive/voice-over messages.
  This is a measure of code surface, not a claim that every unused message is
  required for CarPlay.

### 5.2 AirPlay command schemas and capabilities

**What exists:** 14 command types are deserialized into typed plists and
re-serialized (`carplay/catplay_carplay/src/msg/commands/command.rs`). The
receiver handles `modesChanged` and `iAPSendMessage` locally
(`carplay_rx/sink/receiver.rs:1265-1292`); other commands are forwarded to the
sink/Car Manager, which proxies selected types to the car
(`c2a/catplay_c2a/src/proxy_rpc/car_manager.rs:1150-1201` for iPhone→car and
`:1256-1270` for car→iPhone).

**Verified gaps**

- **OPTIONS advertises methods that dispatch does not implement.** The
  response lists `ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, POST,
  GET, PUT, GET_PARAMETER, SET_PARAMETER` (`receiver.rs:687-692`), but the
  dispatch match (`:510-539`) has no `ANNOUNCE`, `PAUSE`, or `PUT` arm, and
  `FLUSH` always returns `NotAcceptable` (`:694-700`).
- **Silent no-ops.** `POST /feedback` returns 200 with no processing
  (`receiver.rs:533`), `POST /audio-mode` returns 200 with no processing
  (`:535`), `SET_PARAMETER` is logged and ignored (`:566-573`), and
  `GET_PARAMETER` answers only `volume` (`:544-564`).
- **Capability passthrough is two features.** `negotiate_proxied_features`
  only forwards `AltScreen` and `ViewAreas`
  (`car_manager.rs:1356-1366`). `ControllerFeature` also names `UiContext`,
  `CornerMasks`, `FocusTransfer`, `Hevc`, `SessionManagement`, `LogTransfer`,
  `iAPChannel`, `VehicleStateProtocol` and `VideoPlayback`
  (`msg/enums.rs:48-72`), and the transmitter's feature array lists most of
  them but is assigned to `_features` and unused
  (`carplay_tx/transmitter.rs:251-270`).
- **Feature-bit semantics need an authoritative check.** Several comments in
  `common/features.rs` differ from the unofficial AirPlay bit table [U] at
  bits 26/27/29/30 (e.g. CatPlay names bit 26 `AUDIO_AES_128_MFI_SAP_V1`, the
  unofficial spec names `HasUnifiedAdvertiserInfo`). CarPlay-specific meanings
  may differ; this is flagged as unverified, not asserted wrong [M].

### 5.3 Authentication and session lifecycle

**What exists:** HAP pair-setup with the CarPlay magic PIN, pair-verify,
MFi-SAP auth-setup, FairPlay, and stream key derivation
(`carplay/catplay_carplay/src/pairing/pairing_helper_rx.rs:20-62,193-240`).
A separate verify-only peer policy exists for the restricted AirPlay mirroring
path (`:68-101`).

**Verified gaps**

- **Pairing downgrade is enabled for the CarPlay profile.**
  `ALLOW_PAIR_SETUP_DOWNGRADE: bool = true` (`carplay_rx/sink/receiver.rs:216`),
  and the guard at `:506-508` is skipped when it is true. `allow_unpaired`
  only returns true for `/pair-setup`, `/pair-verify`, `/auth-setup` or an
  already-encrypted state (`pairing_helper_rx.rs:173-191`), but with the
  downgrade flag the later match still serves unpaired `GET /info`,
  `POST /info`, and `POST /command`. This should be re-checked against the
  intended threat model; if unintended, an unpaired client can reach
  command/info handlers.
- **Pair-setup is deliberately bypassed on the transmitter path.**
  `wants_pair_setup: false` (`carplay_tx/transmitter.rs:286`); the adjacent
  comment says a Mercedes unit stores identity in RAM and loses it when the
  driver exits the car, so pairing is skipped for faster connection. This is a
  compatibility trade-off, not automatically a bug, but it weakens the claimed
  session lifecycle and should be documented as such.
- **SessionManagement is advertised as a feature name but has no
  implementation.** A search finds it only in the enum and the unused
  transmitter feature list (`msg/enums.rs:60`, `carplay_tx/transmitter.rs:261`,
  diagnostics code). The same is true for `LogTransfer` and `iAPChannel`.

### 5.4 Audio timestamps

**What exists:** `StreamDescriptionResponse` and `StreamFeedback` model
`sample_time`, `timestamp`, and `timestamp_raw_ns`
(`msg/stream_desc.rs:128-168`); `RtcpTimeSyncPacket` implements Apple-style
RTCP NTP request/response parsing (`clock/rtcp_timesync.rs`). The normal
AirPlay SETUP path also creates a timing client and media clock
(`carplay_rx/sink/receiver.rs:1157-1213`); the screen receiver uses that clock
(`receiver.rs:932-944`) and HID report timestamps are encoded with it
(`carplay_rx/sink/session_handle.rs:126`). The restricted mirror audio anchor
consumes the car's `StreamDescriptionResponse.sample_time`
(`c2a/catplay_c2a/src/airplay_owner_port.rs:34`;
`c2a/catplay_c2a/src/proxy_rpc/car_manager_airplay_tests.rs:676-686`).

**Verified gaps**

- **The normal CarPlay audio path does not consume the stream/feedback
  timestamps.** `StreamDescriptionResponse`/`StreamFeedback` fields are parsed,
  but normal audio pacing is latency-based; the media clock is used for screen
  and HID, and `sample_time` is consumed only by the restricted mirror audio
  anchor.
- **`POST /feedback` is a no-op** (`receiver.rs:533`), so the sender receives
  no useful timing feedback.
- **Advertised audio latencies are zero** in `/info`
  (`carplay_rx/sink/audio_defaults.rs:109-145`), while the legacy stream
  conversion enforces a 250 ms minimum (`msg/stream_desc.rs:82-83`). The two
  statements disagree.
- **The PLL is disabled** (`clock/media_pll.rs:24` `DISABLE_PLL: bool = true`).

### 5.5 Display, view area and screen negotiation

**What exists:** `Display` models pixel/physical size, EDID, features, UUID,
`initialViewArea`, `viewAreas`, `safeArea`, `viewAreaStatusBarEdge`,
`cornerMasks`, `zoomFactor`, `properties` ("Instrument Cluster"), and
`StreamType::AltScreen` (`msg/info.rs:132-187`, `msg/streams.rs:16-18`). The
Car Manager proxies `AltScreen`/`ViewAreas`, opens an alt screen stream and
tears it down (`c2a/.../car_manager.rs:931-991,1356-1366`).

**Verified gaps**

- **No display-panel model.** `displayPanels` is known but not modeled: a test
  inserts it as an "unmodeled field" (`msg/info.rs:309-316`), and
  `updateDisplayPanels` is only a comment (`command_types.rs:30`). Public
  analysis [H] describes a three-level model: DisplayPanel → VideoStream
  (origin/z-order) → ViewArea/SafeArea. CatPlay models the display record and
  view areas but not panels/stream placement.
- **`updateViewArea` is not implemented** (`command_types.rs:32`). Public
  research [H] shows it selects a *pre-declared* view-area index with
  `adjacentViewAreas` and an animation duration; it does not mutate geometry.
- **At most one alt display.** The Car Manager comment states that without
  `altScreen` only the main display can be driven and that additional displays
  are not advertised (`car_manager.rs:1110-1112`); `restrict_to_main_display`
  truncates to one display when needed (`:1368-1371`). Public analysis [H] says
  CarPlay supports up to two instrument clusters.
- **Corner masks are parsed but not negotiated.** `corner_masks` is a field
  (`msg/info.rs:161`) but `CornerMasks` is not in `PROXIED_FEATURES`
  (`car_manager.rs:1360`).

### 5.6 HID and vehicle state

**HID exists:** hand-written USB-HID descriptors and reports for knob
(minimal/basic/full), single/multi touch (with and without cancel), touchpad,
media buttons, telephony buttons, and proximity (`carplay/catplay_hid/src/*.rs`).
`PrimaryInputDevice` models touchscreen/touchpad/knob (`msg/enums.rs:16-29`);
HID event timestamps are translated from car to phone clock
(`car_manager.rs:1228-1239`).

**Verified gaps**

- **No dPad descriptor and no focus-transfer implementation.** A search for
  `dPad`/`DPad` finds no HID code. Public analysis [H] lists dPad and
  focus-transfer as part of Apple's HID/controller taxonomy.
- **Descriptor bytes are not validated against a real iPhone.** The
  descriptors are hand-authored and only self-tested
  (`catplay_hid/src/lib.rs` tests). There is no recorded device-acceptance
  fixture in the repo.
- **Vehicle state is essentially absent.** `ControllerFeature::
  VehicleStateProtocol` is only a name (`msg/enums.rs:65`,
  `c2a/.../headunit_diagnostics.rs:28`); `CommandUpdateVehicleInformation` is
  an empty TODO (`command_structs.rs:124-128`, `command_types.rs:26`); the
  `/info` vehicle-information field is commented out (`msg/info.rs:79`); no
  `VehicleStatusUpdate` handling exists outside the generated CSM. The
  identification component is sent (`catplay_carplay_rx_gadget/src/
  iap2_session.rs:351-357`) but carries no live data.
- **Modern VDC/iAP channel is absent.** `iAPChannel` is only an enum/unused
  feature (`msg/enums.rs:63`). Public analysis [H] describes the modern
  Vehicle Data Config characteristic model riding the AirPlay in-band iAP
  channel (`supportsVehicleDataProtocol`), separate from legacy iAP2 vehicle
  status.

### 5.7 GNSS and multidisplay

**GNSS:** The rx gadget can forward `GPRMCDataStatusValuesNotification` and
`LocationInformation` when `has_gps` is true and the phone subscribed
(`catplay_carplay_rx_gadget/src/iap2_session.rs:169-190,282-343,359-371`).
`has_gps` defaults to false (`:89`) and is set true only in a unit test
(`:532`); no C2A code sets it. The transmitter's GPS probe is disabled with
`if false` (`catplay_carplay_tx_gadget/src/carplay_client_session.rs:792-810`).
Location lingo definitions exist (`core/catplay_lingo/src/lingos/lingo_0xe.rs`)
but are not a data source. Net: no runtime GNSS path is wired, matching the
README's "incomplete GPS sync" limitation.

**Multidisplay:** CatPlay supports main screen plus one `AltScreen` stream
(`msg/streams.rs:16-18`, `car_manager.rs:931-991`). It has no display-panel
array, no origin/z-order, and no second alt screen; see §5.5.

## 6. Prioritized gap matrix

Priority: **P1** = correctness/security or major feature; **P2** = negotiated
feature or observable incompatibility; **P3** = robustness/tooling.
Provenance/licensing is raised to P1 when it gates publication, as in PA-13.
Confidence reflects evidence class, not severity.

| ID | Area | Gap | Evidence (exact) | Class | Pri | Fixture |
| --- | --- | --- | --- | --- | --- | --- |
| PA-01 | Capabilities | Only `AltScreen`+`ViewAreas` proxied; other negotiated features dropped | `c2a/catplay_c2a/src/proxy_rpc/car_manager.rs:1356-1366`; `msg/enums.rs:48-72` | [A][H] | P1 | F-02 |
| PA-02 | Audio time | Normal CarPlay audio ignores stream/feedback timestamps; `/feedback` no-op; `/info` latency 0 vs 250 ms minimum | `msg/stream_desc.rs:128-168`; `receiver.rs:533,1157-1213`; `session_handle.rs:126`; `audio_defaults.rs:109-145`; `stream_desc.rs:82-83` | [A][H] | P1 | F-03 |
| PA-03 | Auth | Pairing downgrade allows unpaired `/info` and `/command` on CarPlay profile | `receiver.rs:216,506-508`; `pairing_helper_rx.rs:173-191` | [T] | P1 | F-06 |
| PA-04 | iAP2 | `IdentificationRejected` is fatal; no parameter-strip retry | `async/catplay_iap2_client/src/tokio/session_helper.rs:109-112`; Apple behavior [H] | [H] | P1 | F-01 |
| PA-05 | Display | No `displayPanels`; `updateDisplayPanels`/`updateViewArea` missing; one alt screen only | `msg/info.rs:309-316`; `command_types.rs:30,32`; `car_manager.rs:1110-1112,1368-1371` | [A][H] | P1 | F-04 |
| PA-06 | AirPlay cmd | 10 command types unimplemented; OPTIONS over-advertises; FLUSH always 406; SET_PARAMETER ignored | `command_types.rs:23-35`; `receiver.rs:510-539,687-700,566-573` | [U][H] | P2 | F-05 |
| PA-07 | Vehicle | No legacy vehicle status and no VDC/iAP channel | `msg/enums.rs:65`; `command_structs.rs:124-128`; `msg/info.rs:79` | [A][H] | P2 | F-07 |
| PA-08 | GNSS | No runtime GPS source; `has_gps` never set; tx probe disabled | `iap2_session.rs:89,532`; `carplay_client_session.rs:792-810` | [A][T] | P2 | F-08 |
| PA-09 | HID | No dPad/focus transfer; descriptors unvalidated against device | `carplay/catplay_hid/src`; [H] taxonomy | [H] | P2 | F-09 |
| PA-10 | Audio format | u128 formats truncated to 64-bit wire; `/info` latency 0 vs 250 ms minimum | `msg/streams.rs:57-275`; `msg/info.rs:247-271`; `audio_defaults.rs:109-145`; `stream_desc.rs:82-83` | [T] | P2 | F-10 |
| PA-11 | iAP2 direction | Generator discards Apple `source`; direction duplicated by hand | `core/catplay_csm/examples/schemagen.rs:41`; `iap2_session.rs:282-343` | [H] | P3 | F-11 |
| PA-12 | Session | Power messages declared but not sent; device time disabled; EA session disabled; transport IDs TODO | `iap2_session.rs:299-311,330-337,456-486`; `carplay_client_session.rs:767-780` | [T] | P3 | F-12 |
| PA-13 | Provenance | Generated from Apple internal spec archives/ATS spec; no root LICENSE | `iap2.rs:1-4`; `lingo_0x0.rs:1-2`; `examples/.gitignore` | [T] | P1 | F-13 |

## 7. Proposed deterministic test fixtures

These are offline fixtures; none requires a phone, car, or MFi credential.

| ID | Fixture | Assertion |
| --- | --- | --- |
| F-01 | Synthetic `0x1D03 IdentificationRejected` carrying a parameter bitmap, followed by a second `0x1D01` and `0x1D02` | First identification is retried without rejected params; second rejection is fatal; no infinite retry |
| F-02 | Capability matrix: phone offers all 14 features, car enables each subset | Negotiated list equals intersection of the explicitly supported set; unsupported features are never advertised |
| F-03 | Synthetic RTP audio + RTCP time-sync response + `/feedback` request | Media clock is used where negotiated (screen/HID); the audio PTS policy is explicit; `/feedback` fields are answered or documented no-op; unsynchronized input fails closed |
| F-04 | `/info` with `displayPanels` (main + 2 alt), 2 alt streams, 2 view areas and `initialViewArea`; then `updateViewArea` index switch | Displays/streams are routed by UUID; view-area switch selects a declared index and preserves stream identity |
| F-05 | Golden plists for all 14 command types plus the 10 named-but-unimplemented ones | Each command either dispatches with a typed effect or returns an explicit documented status; no silent "OK" for unimplemented commands |
| F-06 | Unpaired `GET /info`, `POST /command`; then paired equivalents | Unpaired requests are rejected on the CarPlay profile; paired requests succeed |
| F-07 | Legacy `StartVehicleStatusUpdates`/`VehicleStatusUpdate` and a VDC characteristic request/response | Subscription gating; values round-trip; unknown characteristics fail closed |
| F-08 | `FeedGpsGprmc`/`FeedGpsNmea` with `gps_sub` true and false | Forward only while subscribed; no send when inactive; identity only advertises location when a source exists |
| F-09 | Golden HID descriptors and reports for knob/touch/touchpad/dPad | Descriptor bytes match recorded golden files; report decode round-trips; unknown report IDs are rejected |
| F-10 | Audio format with bit 64+ (e.g. APAC) and `/info` latency table | High bits are either encoded correctly or rejected loudly; advertised latency equals the value used for scheduling |
| F-11 | Local-only generation check (the Apple archive is git-ignored): compare the archive `source` field with manual `wants_tx`/`wants_rx`; CI uses a small hand-curated golden direction table with documented public provenance | Generated direction matches the manual lists for every message present in the golden table; no Apple-derived table is committed |
| F-12 | Identify wish-list snapshot for USB, wireless, GPS, Wi-Fi variants | Every subscription is justified by an implemented handler; no placeholder IDs in a production identity |
| F-13 | Provenance check: generated-file header hash, archive absent from git, license files | CI fails if the generation input/hash is missing or an Apple archive is committed |

## 8. Verification performed

Offline tests on this host (pinned commit, no network):

- `cargo test -p catplay_iap2_link --offline` → **44 passed, 0 failed**.
- `cargo test -p catplay_csm -p catplay_lingo -p catplay_hid --offline` →
  all targets passed: `catplay_csm` 26 tests, `catplay_lingo` 78 tests,
  `catplay_hid` 6 tests.
- `cargo test -p catplay_carplay --offline --lib` → **could not build on this
  host**: `openssl-sys` could not find an OpenSSL installation. This is a host
  toolchain limitation, not a CatPlay test failure. The CarPlay crate's tests
  were therefore not executed here.

Static checks: message/command/feature inventories and cross-references were
generated with read-only scripts over the pinned tree. No captures were
replayed, no live AirPlay/CarPlay peer was used, and no hardware was touched.

## 9. Provenance and licensing observations

- `core/catplay_csm/src/msg/iap2.rs` is generated from
  `iap2messages-internal.i2mspecarchive` (Apple internal CarPlay Simulator
  asset) with a recorded SHA-256 (`iap2.rs:1-4`); the archive itself is
  git-ignored (`core/catplay_csm/examples/.gitignore`).
- `core/catplay_lingo/src/lingos/*.rs` are generated from
  `Apple ATS Default.lktspec` (`lingo_0x0.rs:1-2`).
- No root `LICENSE`/`COPYING` file exists at the pinned commit. Third-party
  license texts exist for bundled asm
  (`core/catplay_hap/asm/LICENSE.openssl`, `LICENSE.cryptogams`) and
  `vendor/fdk-aac-sys/LICENSE`.
- Public implementations used as references carry incompatible licenses:
  carvex-android is GPL-3.0, UxPlay is GPL-3.0, carplayd is its own license.
  They are reference material only; no code was copied into this report or the
  repo.

Recommendation: before publishing derived protocol tables, have the project
owner document the provenance and licensing of the generated iAP2/lingo
tables. Keep Apple archives out of git. Do not import code from GPL
implementations.

## 10. Recommended follow-ups

Only verified gaps, smallest useful scope:

1. **PA-02** Wire an audio timestamp/feedback anchor (or explicitly document
   that normal CarPlay audio is arrival-time paced).
2. **PA-01** Extend the proxied controller-feature set with an explicit
   allowlist and per-feature tests.
3. **PA-03** Decide and test the pairing-downgrade policy; at minimum add an
   unpaired `/command` regression test.
4. **PA-05** Add `displayPanels` parsing and `updateViewArea` dispatch before
   attempting a second alt display. Coordinate with the existing owners of
   #629 (dynamic view-area transitions) and #572 (multi-display research)
   rather than opening a duplicate workstream.
5. **PA-04** Implement Apple's one-shot `IdentificationRejected` retry.
6. **PA-08/PA-07** Keep GNSS and vehicle data separate: GNSS NMEA/GPRMC source
   first; vehicle status/VDC later.

No follow-up issue is filed for a gap that is only speculative or that the
codebase already documents as an intentional limitation (e.g. PLL disabled).
