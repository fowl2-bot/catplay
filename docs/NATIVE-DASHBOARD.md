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

The home has three full-width buttons. At Hyundai 800x480 each card is
704x81 px at (48,135), (48,231) and (48,327), from the normalized bounds
{60,280|480|680,880,170}. Knob Next/Previous wrap and Select activates. Touch
activates on release over the button the press landed on; sliding off cancels.
Input is accepted only after the screen has been presented.

- Resume CarPlay clears the overlay and requests a phone keyframe. Nothing is
  sent to the car.
- Dashboard opens the existing Home, Connections, Diagnostics and About pages
  locally. The "Pair new phone" action is masked, so idle-only actions
  cannot run. On Home a "Back to session" footer returns to the session home;
  sub-pages keep their Back row. Knob Previous from the first Home row focuses
  the footer, and Select on it returns. #1155 will extend Connections.
- Back to car closes the home and sends the original url-less RequestUI to
  the head unit (the PR 96 behavior). The phone receives nothing. If the head
  unit answers, the phone can open the home again later. A send error or no
  answer within 10 s fails CarManager with CarFailedToRespond, the same
  policy as any other unanswered car command; it is not retried.

While the home or its dashboard is shown, every car HID report is answered OK
to the car and consumed locally; none reaches the phone. Phone disconnect or
lease retirement ends the session home, and a new phone starts clean.

Tests use the real dispatch and overlay paths: 9 CarManager tests (fallbacks,
repeated entry, retired lease, input swallow, dashboard navigation,
Back to car recipient/command, empty head-unit reply and re-entry, Resume,
reconnect), 6 controller tests
(touch and knob) and 2 renderer tests at 800x480. Set
CATPLAY_NATIVE_PREVIEW_DIR to an existing directory while running
`cargo test -p catplay_c2a --lib native_session` to save 800x480 PNG captures
of the home (per focus) and the session dashboard pages.

Limits: no Hyundai hardware run. How the head unit reacts to the forwarded
RequestUI, the keyframe timing on Resume, and whether a touch still held
across Resume reaches the phone as a stale contact are unverified. The
800x480 evidence is synthetic renders only. The 10 s timeout failure path
has no dedicated test.
