# Native dashboard (offline implementation)
Base: 490b7a9ebc4ba6cf2bd4a2a8fb9935130ef7a960. ISSUE-197.
The initial model was developed independently in native-dashboard-offline.axUWXQ
and ported under the delegated work lease. No external UI code imported.

- menu: normalized touch, rotary focus and owner/epoch/device rejection.
- layout: shared half-open safe-area hit and pixel geometry.
- presentation: bounded, read-only view data; unknown status is explicit.
- render_policy: single-flight latest-wins policy, independently tested.
- UiState::NativeDashboard: actual existing framebuffer and H.264 transmitter
  serialization path, using the bundled font and no new rendering dependencies.

The existing overlay policy deliberately does not select NativeDashboard yet.
The real negotiated HID descriptor adapter, safe-area mapping and authoritative
owner/epoch integration are outstanding. The render scheduler is wired into OverlayManager, with host-side lifecycle
regressions. Physical screen handoff remains unverified.
No device tests, firmware builds or production deployment have been performed.

Host verification: cargo test --locked --offline -p catplay_c2a
--no-default-features --features ui native_dashboard. Uses existing private
DawnHA host build environment. The 18 pure tests and four-page H.264 serialization
test are expected to run without hardware.


## Overlay scheduler integration
The existing welcome/pairing policy remains selected by default. The manager
now evaluates desired state before consuming encoded work, tracks one actual
blocking encoder until completion, rejects superseded tickets, invalidates
cache on car/phone peer changes and retries failures with a 200 ms delay.
No pre-rendering before car-screen SETUP; this trades initial latency for
bounded resource use and explicit sink ownership. Hardware timing is unmeasured.

## Negotiated HID adapter
The decoder matches exact existing CatPlay descriptor constructors for full
and minimal rotary controls, single-touch, and single-touch with cancel. It
validates report lengths, reserved bits, coordinate ranges, device/display
UUIDs and owner/epoch. A new binding or malformed input requires a neutral
report before another action. Touch outside the stable rectangle cancels
capture. Relative wheel reports deliberately produce one navigation step per
report; absolute joystick axes are not interpreted. The basic knob descriptor
has a report-count inconsistency and is not supported. Unknown descriptors,
report-ID variants and multi-touch are not inferred from byte lengths.
Six new tests cover descriptor mutation/truncation, rotary edges, malformed
reports, touch-to-menu behavior, cancellation and wrong origin. The real i30
descriptor and event cadence remain unverified. The adapter is not yet wired
to CarManager; no existing pairing behavior was changed. Next: bind negotiated
main-display/device UUIDs to a session-specific controller, add opt-in menu
activation and fake-peer handoff tests.

## Experimental runtime entry point
Set CATPLAY_NATIVE_DASHBOARD=1 in a controlled future test to opt in; it is off
by default. CarManager admits only one main display, full-screen geometry,
and one unambiguous supported negotiated HID device. Candidates are bound to the
main display, have a unique UUID and use a supported descriptor. A sole candidate
is selected; several are narrowed by the display's primary input, or by its
touch/knob features when that is absent or unknown, and exactly one must remain.
All other cases use the existing welcome policy and log the failed check. Controller activation requires no phone, owned screen
and an established screen sink. Reports must have a fresh local-clock NTP
timestamp, correct UUID, and a neutral report after activation. The first
successfully submitted native frame establishes the input epoch; subsequent
selections are fenced against the last submitted view. Touch release may
precede focus redraw on the same page. Phone-connected HID is forwarded with
the existing timestamp translation and no local pairing consumption.
At this initial milestone, native-mode raw reports could not confirm pairing.
The explicit request-bound consent implementation described below supersedes
that limitation; experimental mode remains off by default.
No actual i30 descriptor or timing evidence; no vehicle activation.
31 targeted host tests passed, including four controller regressions.

## Native pairing confirmation
The opt-in controller now supersedes the earlier experimental pairing limitation:
the pairing screen displays a six-digit comparison code, and accepts only a
fresh rotary Select or complete touch gesture in the shared confirmation
rectangle. Rotary Back rejects. A change of request or screen owner invalidates
the controller's capture, neutral state, and render token. The BlueZ store
resolves only the identical pending responder, not a new request with matching
device metadata or PIN. Closed and already-resolved responders cannot be reused.
Pairing input is armed at the later of successful frame submission completion
and the scheduled frame PTS (assigned 75 ms ahead of submission start).
There is no additional 75 ms delay after submission completes, and this is
not proof of physical display presentation. Actual timestamp and neutral
report behavior still needs hardware validation, particularly on touch-only HUs.
The UI does not persist pairing frames and redacts rendered text from operation
debug logs; this is not a general audit of every upstream log source.
Default mode remains unchanged. 34 targeted dashboard tests and two BlueZ
request identity tests passed on host. No live pairing or device deployment.

## Dashboard visual and status improvements
Native cards have separate label/value columns, consistent padding and a
high-contrast teal focus rail. Pairing has a highlighted confirmation target.
The renderer uses a clipped pixel rectangle operation and the existing font,
without allocating decorative assets or adding a graphics dependency.
Pixel regressions verify card edges against the hit regions at 320x240,
800x480, 1280x720 and 1920x720, and overflow-safe fill clipping.
Runtime status uses existing phone-peer, projection-stream and registered
BlueZ pairing-agent state (not inferred radio connectivity). Wi-Fi and vehicle
data remain Unknown. Changes not visible on the active page do not redraw it.
37 dashboard tests pass, including pixel tests through the C2A host build.
The standalone framebuffer crate test target additionally needs uncached
nasm-rs; no download was performed, and equivalent tests ran in C2A.
No vehicle access or human visual inspection was performed.

## Input timing and rendered preview
Selection requires a timestamp at or after the submitted view's presentation
time; touch capture may span a focus redraw on the same page, but cannot
cross a page transition. Malformed timestamps from the bound device cancel
capture and require neutral again. Presentation uses the later of submission
completion and frame PTS, not an actual hardware presentation acknowledgement.
An integrated host regression encodes a frame, invalidates its ownership,
rejects the stale completion, and serializes the next native frame.
Five synthetic 800x480 PNG previews are in [native-dashboard-preview](native-dashboard-preview/).
Home and pairing images were visually inspected and exposed a legacy font
baseline and channel packing discrepancy. Native text compensates locally,
leaving legacy screens untouched. Regenerate using the explicit ignored test
native_dashboard_export_preview with CATPLAY_NATIVE_PREVIEW_DIR set to an
existing output directory. All preview data is fictional.
40 normal dashboard tests passed; the explicit preview test also passed.
The shared status producer is available on the separate dashboard branch
(84f95b5f420977eb6276ae17634cbf078037ccc2), not this pinned branch.
Map its typed observations directly after integration rather than adding
another file reader or duplicating runtime state. Vehicle and Wi-Fi data
remain unknown without authoritative observations.

## Native session home from the CarPlay icon (#1153)
Opt-in with CATPLAY_NATIVE_DASHBOARD=1; default behavior is unchanged. While a
phone session runs, CarManager intercepts only a phone RequestUI whose url is
absent (the head unit's CarPlay icon), as in reference PR 96. It opens the
session home only when the native dashboard is configured, CatPlay owns the
screen, the phone peer and lazy screen are present, display ownership allows a
normal screen (no mirroring or overlay priority), and no pairing request is
pending. Otherwise the request is proxied to the car exactly as before. URL
requests, the reverse direction, unsupported configurations and disabled mode
keep the proxy path. A request from a retired phone lease is dropped. A
repeated url-less RequestUI while the home is open is answered without
re-entry. Session and audio streams stay up throughout.

The home is a single screen: Connections, Diagnostics and About rows above
Resume CarPlay and Back to car, which sit side by side (#1159). At Hyundai
800x480 the rows are 704x72 px at (48,96), (48,178) and (48,260), and the two
buttons are 344x101 px at (48,351) and (408,351). Knob Next/Previous wrap over
all five in that order, initial focus is Resume CarPlay, and Select activates.
Touch activates on release over the button the press landed on; sliding off
cancels. Input is accepted only after the screen has been presented.

- Resume CarPlay clears the overlay and requests a phone keyframe. Nothing is
  sent to the car.
- Connections, Diagnostics and About open those pages locally. The
  "Pair new phone" action is masked, so idle-only actions cannot run.
  Connections still opens the phone picker (#1155). Each page's Back row (or
  Select on the knob) returns to the home with that row focused. The idle
  dashboard is unchanged.
- Back to car closes the home and sends the original url-less RequestUI to
  the head unit (the PR 96 behavior). The phone receives nothing. If the head
  unit answers, the phone can open the home again later. A send error or no
  answer within 10 s fails CarManager with CarFailedToRespond, the same
  policy as any other unanswered car command; it is not retried.

While the home or one of its pages is shown, every car HID report is answered OK
to the car and consumed locally; none reaches the phone. Phone disconnect or
lease retirement ends the session home, and a new phone starts clean.

Tests cover the real CarManager dispatch and overlay paths, the controller
(touch and knob) and the renderer at 800x480. Set CATPLAY_NATIVE_PREVIEW_DIR
to an existing directory while running
`cargo test -p catplay_c2a --lib native_session` to save 800x480 PNG captures
of the home (per focus) and its pages.

Limits: no Hyundai hardware run. How the head unit reacts to the forwarded
RequestUI, the keyframe timing on Resume, and whether a touch still held
across Resume reaches the phone as a stale contact are unverified. The
800x480 evidence is synthetic renders only. The 10 s timeout failure path
has no dedicated test.

## Idle clip preview (#1149)
A one-shot preview of a short H.264 clip on the idle dashboard. Off by default.
No hardware run or head-unit decoder check has been done.

Configuration (both are needed):

- `CATPLAY_NATIVE_DASHBOARD=1`
- `CATPLAY_IDLE_CLIPS_DIR=<directory>` containing any of `Pickup.h264`,
  `Play.h264` and `Charge.h264`. Unset or empty means no file access. Files are
  read once per car session; an unusable file is logged and skipped. The clips
  are not part of this repository.

Trigger: open About and press Select on the knob, or tap "Preview animation".
Each trigger plays one clip once, in the order above, then shows the About page
again. Nothing starts on its own: there is no parked signal to gate it.

Restrictions:

- Car display exactly 800x480 with a frame rate of at least 24.
- Raw Annex-B, Baseline profile, 800x480, one SPS/PPS for the whole file, first
  picture IDR, one slice per picture, at most 240 pictures and 4 MiB. SPS/PPS
  are sent as stream configuration. Picture NAL units are sent unmodified,
  without transcoding. Timing is a fixed 24 fps; timing data in the file is
  ignored.
- The dashboard's negotiated screen stream must accept these H.264 pictures.
  This has not been checked on a head unit.

The preview ends, and the static page follows with a new keyframe, on any car
input (that input does nothing else), a phone or phone screen arriving, a phone
connecting, a pairing request or window, a car RequestUI or keyframe request, a
change of the dashboard page content, a stall of 500 ms or a sink that needs a
keyframe. Losing the screen or a mirror reservation ends it without sending
anything further. The animation does not indicate a connection.

Playback submits at most one picture per reconcile and never waits for the sink.
After a short delay the schedule shifts, because delta pictures cannot be
dropped.

Tests: `cargo test --offline -p catplay_c2a --lib idle`. To check the real
clips, run the `project_clips` test with `-- --ignored` and
`CATPLAY_IDLE_CLIPS_DIR` set.

## Layout designer (#1164, offline only)

Opt in with `CATPLAY_NATIVE_DASHBOARD=1` and `CATPLAY_LAYOUT_DESIGNER=1`. Without
the second flag the dashboard behaves as before, and without the first nothing
changes in passthrough.

The idle About page gains a "Layout designer" row. It is not offered during a
CarPlay session. The screen draws the display to scale with the CarPlay viewport,
the widget cells and their pixel sizes.

- Presets: Fullscreen, Widgets right, Widgets left, Bottom strip. "Widgets right"
  puts CarPlay on the left, nearer a left-hand-drive driver; "Widgets left" suits
  right-hand drive.
- Bigger and Smaller change the CarPlay share by moving the strip edge in 16 px
  steps. A side strip is at least 160 px and a bottom strip at least 96 px. Either
  may take up to half the display (width for a side strip, height for a bottom
  strip), and CarPlay keeps at least 480x320. The default strip is a quarter of
  that axis, capped at 480 px (side) or 240 px (bottom).
- Swap moves the strip right, left, then bottom.
- Reset returns to the last applied layout. Cancel and Back discard the draft.

**Apply does not change the video.** The proxy video path does not read the
layout. See `SPLIT-SCREEN-OFFLINE-QUALIFICATION.md` for what live split screen
still needs.

Apply saves the layout to `[split_screen]` in the config file the receiver loaded
(`./c2a.toml`, else `/etc/catplay/catplay.conf`), and the dashboard starts from it
after a restart (#1171). Cancel and Back write nothing.

- It writes `split_mode` and `split_strip` (the key is removed for the default
  thickness), plus `split_widgets` only when the file's list cannot produce the
  applied layout. All other bytes, including comments, stay as they were.
- The new document goes to a temporary file beside the config, is synced and is
  renamed over it. Owner and permissions are kept, and a symlink stays a symlink.
- If the file is missing, read-only or on a read-only filesystem, or cannot be
  edited safely (invalid TOML, an inline `split_screen` table that lacks a key),
  nothing is written. The layout stays in memory, and the "Layout designer" row
  shows "Not saved: ..." until a later Apply succeeds. The log has the cause.

To save PNGs of every preset at 800x480, 1920x720 and 2560x1600:

```sh
CATPLAY_NATIVE_PREVIEW_DIR=/tmp/designer cargo test -p catplay_c2a --lib layout_designer
```
