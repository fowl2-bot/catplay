# Desktop receiver multitouch research and bench plan (#555)

2026-12-03 AEDT. Scope: two native touchscreen contacts, experimental and
opt-in. No live phone, radio, or digitizer testing in this worktree.

## Evidence and limits

- Apple, [Developing CarPlay Systems (WWDC16)](https://developer.apple.com/videos/play/wwdc2016/722/):
  high-fidelity touch allows continuous finger tracking. This alone does not
  imply a second contact or specify its encoding.
- Apple, [Turbocharge your app for CarPlay (WWDC25)](https://developer.apple.com/videos/play/wwdc2025/216/?time=743):
  iOS 26 supports multi-finger navigation gestures on capable vehicles,
  including pinch, rotation and pitch. The app/phone decides the gesture;
  the receiver should transmit contacts, not invent a zoom command.
- Independent receiver prior art:
  [OCBM input pipeline, section 5](https://github.com/lvalen91/ocbm/blob/main/docs/carplay/06_AV_PIPELINE.md)
  reports two-contact hardware verification on 2026-08-15; its report consists
  of two 6-byte slots, transducer index 0/1, touch bit, absolute 16-bit LE
  X/Y. The display UUID ties the HID descriptor to a display. The report
  is sent through the existing event-channel HID command.
  [EntryNav2-CarPlay](https://github.com/oguzkarcan/EntryNav2-CarPlay/blob/main/PROGRESS.md)
  independently describes the same two-contact layout and slot tracking.
  [HID usage names](https://github.com/gregkh/usbutils/blob/master/usb-spec.h)
  corroborate the Digitizer Transducer Index usage (0x38).
- The local CatPlay baseline f6fe86a350cc02f0483f53ddc86390819846eb9e has
  single/cancel touch descriptors and separate high-/low-fidelity display
  feature flags; no explicit multitouch flag or controller acknowledgement
  in the desktop sink. The native dashboard recognizes exact single-contact
  descriptors only; this change does not extend dashboard-side decoding.
- The private reference inventory at ae51f5cadbfcb7f4478ca3662aea966de2eda254
  and earlier research checkout at b4b9b1ef0669d9d2df0a67e1e4963eb909299d54
  contain firmware/board reference material but no identified sanitized
  two-contact /info plus HID event capture. Public prior art is not an
  authorized local capture; no private SDK source is imported.
- Microsoft [pointer flags](https://learn.microsoft.com/en-us/windows/win32/inputmsg/pointer-flags-contants),
  [capture changed](https://learn.microsoft.com/en-us/windows/win32/inputmsg/wm-pointercapturechanged),
  [pointer leave](https://learn.microsoft.com/en-us/windows/win32/inputmsg/wm-pointerleave):
  cancellation and capture loss terminate the relevant pointer. The existing
  minifb subclass observes pointer messages and filters promoted mouse input.

## Protocol and admission

Single-touch remains the default 5-byte report. The experimental two-contact
descriptor is constructed by extending the existing CatPlay single finger
collection with an 8-bit transducer index and repeating the collection.
Both have the same advertised display geometry and a 48-bit input payload.
The full report is 12 bytes; there is no report-ID prefix or Windows
contact-count field. No pressure, tilt, cancel bit, or gesture is invented.
Stable slots retain their last coordinates through release; the released
slot's touch bit is zero. A third contact is ignored until a fresh Down.

Start the Windows receiver using its existing arguments plus
`--multitouch`. The UI must successfully install its Win32 hook and
Windows must report a ready integrated/external multi-input digitizer with
at least two supported touches. At the first session /info, advertise the
two-contact descriptor, high-fidelity touch and touchscreen primary input
only when opted in and ready before screen opening. Otherwise the session
advertises the unchanged single-contact descriptor. Mode and geometry are
frozen for the session; reconnect to change them. Distinct HID UUIDs avoid
confusing the two report formats across sessions. No new feature bit is
inferred.

This is receiver-side capability advertisement/format selection, **not
proof of a distinct phone acknowledgement**. No public evidence of a
separate multi-contact acceptance flag was found. If the phone does not
handle the experimental descriptor, reconnect without the option. Mouse
fallback in an already-advertised multi session uses slot zero of a
12-byte report, never sends a 5-byte report under the multi HID UUID.
Trackpads are not converted into fake touchscreen contacts.

Native capture is bounded at two IDs and 256 queued events. Adjacent
updates may be coalesced; an overflow that would lose a contact boundary
resets both slots. Focus/capture loss and cancellation release contacts.
The UI discards queued contacts on generation/eligibility transitions;
the receiver rechecks the active generation and validates the report
format under the same lock as session/ownership. Both contact bits are
cleared on teardown, video generation reset and capture readiness loss.
The existing AirPlay HID command API is best-effort (underlying task queue
is not bounded/acknowledged by this feature); wire delivery and release
ordering under network failure are unverified. No promise of a phone-side
release if the transport has already failed.

## Offline verification and remaining bench gates

- HID tests: standalone rustc test 6/6, including both slot payloads and
  96 total input bits with matching axes.
- Desktop default-feature library tests: 116/116, including synthetic
  pinch, stable slots, out-of-order release, third-finger rejection,
  letterbox exclusion, pointer queue and overflow.
- Actual Win32 capture module type-checked as MSVC-target Rust metadata.
- Full desktop receiver tests passed 28/28 on jLap in the existing CatPlay
  Linux build container (`catplay-build linux test --locked --offline
  --manifest-path experiments/catplay_desktop_receiver/Cargo.toml`), including
  session gating, descriptor freeze, reconnect and invalid reports. This
  resolves the DawnHA missing OpenSSL development headers without modifying
  the host. Tested source: 524592fe323e04cf065d709852b4b4d7a3aa9c21;
  Orch operation op-1966-q72xaa.
- Full integrated desktop-feature MSVC build/link and independent review
  pending. No live device changes.

Bench plan on an authorized multitouch Windows device and iPhone:
1. Compare sanitized /info for default and opted-in sessions; verify the
   5/12-byte report format matches the advertised descriptor and UUID.
2. Check mouse, tap, drag, two fingers in Apple Maps, independent lift,
   third finger, focus/capture loss and reconnect during a contact. Observe
   phone-side gestures, no stuck contacts or mouse double-emission.
3. Confirm fallback on non-multitouch hardware, capture installation
   failure and opted-out reconnect; exercise resolution change and
   reconnect in coordination with #479 and keyboard controls #470.
4. Record iOS version, device capabilities, accepted/rejected event
   commands, and sanitized descriptor/report fixtures. Do not log
   credentials or touch data outside the controlled test.
