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
owner/epoch integration are outstanding. The render scheduler is not yet wired
into OverlayManager; do not infer that stale-frame handling is fixed on device.
No device tests, firmware builds or production deployment have been performed.

Host verification: cargo test --locked --offline -p catplay_c2a
--no-default-features --features ui native_dashboard. Uses existing private
DawnHA host build environment. The 18 pure tests and four-page H.264 serialization
test are expected to run without hardware.
