# CarPlay in-session view-area transitions (issue #629)

Research date: 2026-12-09. Base: `42bf5f8398a10ce4b44f3e5df122daa103748b7c`.
No hardware, iPhone, car, radio, firmware or live activation was used.

## 1. Question and scope

Can CatPlay switch the projected CarPlay layout in-session without a full
reconnect, and if so, which message moves the picture, what payload does it
carry, and how does the receiver learn that the switch actually happened?

This note separates five things that are easy to conflate:

1. **Predefined view areas** - a list negotiated once in `/info`.
2. **Arbitrary runtime geometry** - changing that list while a session runs.
3. **Local scaling** - the receiver scaling the arriving picture to its window.
4. **Stream restart** - tearing down and re-opening the video stream.
5. **Session reconnect** - a new AirPlay session.

## 2. Pinned public sources

All repositories were fetched read-only on 2026-12-09 and are pinned by commit:

| Source | Pinned commit | Used for |
| --- | --- | --- |
| `lvalen91/ocbm` | `788ec9f3d996a4ee9c4216db40ccbbf99385e007` | Device-tested view-area declaration, switch policy, in-band rect, failure classes |
| `lvalen91/carplayd` | `4eb254499aa00f456aea91d00755cf150c7d18a4` | Apple behavioural reference derived from the Xcode CarPlay Simulator |
| `lvalen91/carlink_linux` | `fbbfa59400dac4704f34a5d76e745080ce7d6338` | SDK capability map (`viewAreas` token, `carEndpoint_updateViewArea`) |
| `harman-f/mhi2_altscreen_carplay` | `b0efcbfa190ccba85002cedd79f3709ad5ed48eb` | Vehicle-tested two-preset contract and apply model |
| `Vizualyse/idrive-apps` | `9766d42b9c1250c7e78461ea070194fcd2ec6461` | Corroborating alt-screen/view-area records |

Provenance tags used below:

- **[A]** authoritative public Apple material (WWDC session), as quoted by a
  pinned public source; not re-verified against a licensed specification.
- **[T]** device/vehicle-tested observation published by a pinned source.
- **[H]** reverse-engineering or SDK-disassembly-derived analysis.
- **[U]** unofficial, explicitly incomplete reverse-engineered material.
- **[L]** local CatPlay assumption or product decision, not protocol-proven.

The licensed MFi/CarPlay Accessory Interface Specification was **not**
available and was not consulted. No claim below is sourced from it.

## 3. Findings

### 3.1 Direction and payload

- `requestViewArea` travels **iPhone -> accessory**. Payload:
  `{type:"requestViewArea", params:{uuid:<display UUID>, viewAreaIndex:<int>}}`.
  It is **advisory**: the picture does not move until the accessory answers.
  Five unanswered presses kept the session healthy. [T/H] (`ocbm` `events.rs`
  `send_update_view_area`/`request_view_area`; `mhi2.../NAVIGATION_COMPOSITION_AND_SAFEAREA.md` §"Selecting an already-declared ViewArea")
- `updateViewArea` travels **accessory -> iPhone**. Payload:
  `{type:"updateViewArea", params:{uuid, viewAreaIndex, animationDurationMillis, adjacentViewAreas}}`.
  The display key is `uuid`, not `displayUUID`. `adjacentViewAreas` is the
  adjacency **from the new area**. [H/T] (`ocbm` `events.rs`: payload read from
  the unstripped `CarPlaySDK.framework`, argument order settled from
  `AirPlayReceiverSessionViewAreaUpdate` @ `0x273258-0x2732d4`; corroborated by
  CINEMO's `UpdateViewArea(uuid: %s, duration: %ums, area id %u)` log).
- There is **no** wire message named `viewAreaChange`, and no rectangle is
  carried by either command. [T] explicit negative in `ocbm` docs, two
  independent device-tested receivers.

### 3.2 Predefined areas, not arbitrary geometry

- `viewAreaIndex` selects an entry already declared in `/info`
  `displays[].viewAreas[]` (identified by array index; there is no
  `viewAreaID` on the wire). [H/T]
- Changing the declared set (`viewAreas`, `initialViewArea`,
  `adjacentViewAreas`) is a **renegotiation** and requires a new session.
  [T] `mhi2...` apply model: "Changing the definition ... requires a new
  display-info negotiation"; LIVI marks cluster view-area settings
  restart-required while projection is active.
- Only areas reachable from the current area should be requested. The
  iPhone offers the Dock resize affordance per area when
  `viewAreaTransitionControl: true` is declared **inside that area**.
  [H/T] `ocbm` `info.rs` `view_areas()`; `_AirPlayScreenDictSetViewAreas`
  emits `viewAreaTransitionControl`, `viewAreaStatusBarEdge` and
  `viewAreaSupportsFocusTransfer` per area, only for type-110 main displays.
- Out-of-range indices are **silently clamped to 0 by iOS**, not rejected
  (CarKit: "Resetting to first view area ... out of range"). A bad index
  therefore looks like a successful switch to the wrong area. The accessory
  must validate before sending. [H/T] `ocbm` `info.rs` `declared_view_area_count()`.

### 3.3 The runtime crop arrives in-band

- During the transition the iPhone sends the active rectangle in the
  128-byte header of opcode-1 (`VideoConfig`) records on the screen stream -
  not as a `/command` and not over RTSP.
  Header: `params[1]` = coded width/height (f32 pair), `params[3]` = view
  origin x/y, `params[4]` = view width/height. [H]
  (`ocbm` `06_AV_PIPELINE.md` §3, from `_AirPlayReceiverSessionScreen_ProcessFrames`
  and `ScreenStreamSetViewArea`; CatPlay already decodes this as
  `AvccConfigExtended::view_rect`.)
- The coded size can stay constant while the crop moves. [T] one wireless
  run observed 255 in-band rect updates with constant coded size; the
  alternative (new SPS/decoder) is tolerated by Apple's own receiver, so
  implementations must accept both. [H]
- `animationDurationMillis` is honoured literally from 10 ms to 10 s with no
  protocol floor or cap; geometry settles before the animation envelope ends.
  [T] swept on a 1920x1080 wired panel.

### 3.4 No stream restart and no session reconnect

- A view-area switch does **not** restart the screen stream or tear down the
  session. [T] two independent receivers; `ocbm` notes the iPhone's
  `_ScreenStreamSetSampleEntryAtom` path either no-ops (same avcC) or
  rebuilds the decoder in place, with no TEARDOWN.
- Audio, pairing and iAP2 are not renegotiated by a switch. [L/H] absence of
  evidence; no source shows otherwise.
- A full reconnect is required only to **change the declared set**.

### 3.5 Failure classes (do not conflate)

- Odd pixel value in a declared area (origin or extent): session
  **teardown** (`-16720` from `carEndpoint_copyScreenInfo:7001`).
  Device-proven by one-pixel isolation. [T]
- Undersized area: `viewAreaTooSmall` **lockout**, black area, session
  survives; the floor is panel-dependent. [T]
- Area outside the panel: refused declaration/teardown. [T]
- `adjacentViewAreas` containing the initial area: degenerate declaration. [T]
- `cornerMasks` together with a `safeArea` in the same display: validator
  hard failure. [H/T]

### 3.6 Touch and local scaling

- The HID touchscreen descriptor is negotiated once with the **full display**
  logical maximum. [L] derived from the `/info` HID descriptor shape.
- Touch is sent in the display/stream coordinate space; the receiver is the
  one that knows the active crop and must translate window coordinates into
  that space. [L] inference from the fixed descriptor plus the in-band crop;
  **not device-proven** which coordinate space iOS expects after a switch.
  This implementation makes the mapping explicit and deterministic, keeps
  the old full-display mapping when no crop is known, and stays default-off.
- Local window scaling (drag/resize) is purely local presentation math and
  must not generate protocol traffic. It is preserved.

## 4. Current CatPlay assumptions in the tree

- `Display` already models `view_areas`, `initial_view_area`,
  `adjacent_view_areas`, `view_area_transition_control` and nested
  `safe_area` (`carplay/catplay_carplay/src/msg/info.rs`).
- `updateViewArea` is modelled only as an outbound command
  (`CommandUpdateViewArea`, `command_types.rs` marks it `FromAccessory`).
- `requestViewArea` is **not modelled** and there is no runtime switch
  policy.
- `AvccConfigExtended::view_rect` is decoded from `VideoConfig` but no
  consumer commits it to the presentation/touch transform.
- `view_area_transition_control` is currently emitted at **display** level
  by the declaration helper, while the public evidence puts it **inside each
  view area**. The display-level field is retained for proxy round-trip
  fidelity, but new declarations must emit the per-area shape.
- Phase 1 already exists behind a dual gate
  (`CATPLAY_VIEW_AREAS_EXPERIMENTAL` + explicit opt-in) and validates even
  extents, containment and adjacency.

## 5. Implementation decision

Supported offline, behind the existing default-off dual gate:

1. Model inbound `requestViewArea`.
2. Add a pure transition policy: negotiated-feature check, declared-index and
   adjacency check, debounce/coalescing, drag deferral, generation fence,
   and crop-confirmation before committing the active area.
3. Answer a valid request with `updateViewArea` (adjacency from the new area).
4. Treat a `VideoConfig` view-rect-only change as a crop change, not a new
   video epoch: never reset the decoder/generation or drop touch for it.
5. Map touch through the observed crop in the desktop viewport, preserving the
   existing full-display mapping when no crop is known.
6. Keep declared-set changes on the existing explicit reconnect path.

Explicitly **unsupported / not claimed** here:

- No hardware or native device acceptance; default stays off.
- No arbitrary runtime geometry (`updateDisplayPanels`) and no second display.
- No claim that iOS expects touch in stream coordinates after a switch.
- No local window-resize-driven automatic view-area selection yet; the
  policy accepts a caller-provided target and debounces it, but no product
  preset UI is added in this change.
- No fast reconnect is added: the declared set is the only reconnect cause,
  and the existing reconnect path already covers it.
