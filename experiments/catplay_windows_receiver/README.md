# Windows receiver: local authorised MFi backend

Native build, from the repository root in an x64 MSVC developer shell:

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path experiments/catplay_windows_receiver/Cargo.toml --features catplay_carplay/vendored-native
```

## Dev iteration profile

The dev profile builds the vendored native codec sources (FDK-AAC, OpenH264,
Opus) at opt-level 3, so iteration stays on a single profile:

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path experiments/catplay_windows_receiver/Cargo.toml --features catplay_carplay/vendored-native
.\target\x86_64-pc-windows-msvc\debug\catplay-windows-receiver.exe
```

Rebuilds touch only the workspace crates; the native dependencies keep their
previous artifacts. Switching to `--release` recompiles every native
dependency from scratch, so use `--release` only for packaging. On Windows,
`vendored-native` builds Opus bundled and dynamically linked; the build stages
the freshly built `opus.dll` beside `catplay-windows-receiver.exe`
automatically. If staging reports no `opus.dll`, check that `LIBOPUS_STATIC`
is not set for the dev build, or link Opus statically by setting
`LIBOPUS_STATIC=1` (no DLL is then required or staged).

## Portable Windows x64 package

Build the release executable in an x64 MSVC developer shell and package it with
Python 3. Use the executable from your Cargo target directory. Set
`LIBOPUS_STATIC` for the build below so the packaged executable can start
without a separate `opus.dll`. The target Windows PC needs the x64 Visual C++
runtime and Windows media components. Use a supported Windows x64 desktop
with Bluetooth and Wi-Fi for live reception.

```powershell
$env:LIBOPUS_STATIC = '1'
cargo build --release --locked --target x86_64-pc-windows-msvc --manifest-path experiments/catplay_windows_receiver/Cargo.toml --features catplay_carplay/vendored-native
py -3 experiments/catplay_windows_receiver/package-portable.py --exe experiments/catplay_windows_receiver/target/x86_64-pc-windows-msvc/release/catplay-windows-receiver.exe --output CatPlay-Windows-x64.zip
```

The ZIP contains the executable and this README. Identical inputs produce the
same archive and SHA-256. Package validation checks the PE format; use the receiver
you built from the trusted source checkout. The package is unsigned. Review third-party notices before redistributing it. Keep authorized MFi files
and receiver state in their own directories outside the extracted package.

Extract the ZIP to a user-owned directory and open the executable to enter
setup. You can create a shortcut to the executable in your user Start menu.
Login startup is an explicit setup option, and at login it opens only setup.
Before moving or removing the package, stop the receiver, turn off **Open
CatPlay at Windows login** if enabled, and quit. Then remove the shortcut and
the extracted folder. Keep the app's user configuration, pairing state, and
logs if you want them available to a rollback binary. The current source
repository has no Windows packaging CI job.

## Native setup (existing LAN)

Open the Windows executable without arguments, or pass `--setup`, to configure
and start the receiver. Setup is a persistent native Windows control window, not a PowerShell
launcher. It remains open while the receiver runs. Stop requests orderly
shutdown; Reconnect uses the live transport reconnect path. Closing the
control window requests shutdown and waits for receiver exit. The status
distinguishes a ready receiver from an active CarPlay projection. Select **Detect Wi-Fi** to discover a usable connected WLAN, or enter
the interface and exact SSID. Choose your authorised local MFi directory and
persistent state directory using Browse, leave the password blank to use the
Windows saved passphrase (or enter it manually if unavailable). Fresh setup
selects microphone (when this build supports capture) and experimental
multitouch; clear either checkbox to opt out, and the explicit choice is saved.
**Save and start** validates
the credential and WLAN before starting the existing live receiver. Closing before Start does not start networking or change configuration. The iPhone must already be
paired in Windows Bluetooth settings; a native phone picker appears when necessary. No phone is selected automatically
except a previously explicitly remembered, still-paired device.

Non-secret launch settings are saved separately from display/audio settings in
the user configuration directory (`%APPDATA%\catplay\windows-setup.json` by
default). The exact active WPA2/WPA3 personal profile is checked before reading its
saved passphrase. The password is masked and passed to the live process only through
its environment; it is never stored in this setup file. Receiver pairing and
logs use the selected state directory. Use an existing state directory to
retain its pairing identity. Run setup as the ordinary desktop user, not an
administrator. The GUI executable uses the Windows GUI subsystem so it does not
open a terminal. The normal portable ZIP still contains one GUI executable. The
same Cargo build also produces the optional console-subsystem
`catplay-windows-receiver-cli.exe`, using the identical receiver implementation;
use that companion for terminal/script invocations, pipes, Ctrl+C and exit
codes. The GUI executable still accepts command-line options, but an
interactive Windows shell may not wait for a GUI-subsystem process. Use the CLI
companion when synchronous terminal behavior matters. Existing CLI invocations,
loopback signer support, advanced hotspot mode and the PowerShell WLAN-profile
launcher remain available.

The local signer option uses the existing P-256 software backend. Keep your authorised DER
PKCS#7 certificate (`certificate.p7b`) and DER PKCS#8 key (`identity.pk8`) in a private
directory outside the source tree and build output. Do not copy them into logs, source,
or the executable.

Run the CLI companion with `--check-local-mfi-dir DIR` to check that the certificate is
nonempty and the private key can be decoded. This is a credential-load check, not proof
that the certificate and key match or that an iPhone accepts them. No radio or listener
is started.

For a live bench with a preconfigured network interface and an authorised identity:

```
catplay-windows-receiver-cli --live BT_ADAPTER IFACE SSID --local-mfi-dir DIR --state-dir PRIVATE_STATE_DIR
```

The actual AP must use the same passphrase as the receiver's persistent lab identity;
alternatively supply the matching passphrase in the process environment as
`CATPLAY_LAB_WIFI_PASSWORD`. The receiver does not configure the AP in this entry point.
Direct CLI invocation keeps microphone capture as an explicit `--microphone`
opt-in (and `--multitouch` for multitouch); the setup window's on-by-default
checkboxes do not change unattended CLI consent.

Existing numeric loopback signer addresses remain supported in place of
`--local-mfi-dir DIR`. The direct local mode opens no signer listener.

## Existing LAN (Windows, experimental)

Connect the PC and iPhone to the same trusted WPA personal WLAN beforehand.
Disable router client isolation for those two clients. No hotspot is required.
Bluetooth must remain on for the iAP2 bootstrap.

Use `--check-existing-lan IFACE SSID` to check the actual connected WLAN,
its adapter identity, and its scoped IPv4 / IPv6 link-local addresses, without
starting Bluetooth or requesting the passphrase.

Pair the iPhone through Windows Bluetooth settings first. Use `--existing-lan`
on the live command and select the phone by name/number in the interactive
console. The address is resolved internally from the selected paired Classic
device; no manual MAC entry is required. This mode accepts that peer only over
the existing authenticated/encrypted RFCOMM service, and never reuses an
unrelated cached peer. Supply the matching WLAN passphrase in
`CATPLAY_LAN_WIFI_PASSWORD` locally for this launch; the receiver does not
generate or save this password. The optional `launch-existing-lan.ps1` helper retrieves the exact connected WPA2/WPA3 personal profile through the Windows WLAN API when permitted, otherwise prompts locally after verifying profile security. It does not export the profile or print the key. The current iAP2 Wi-Fi configuration uses the existing WPA2/WPA3 transition enum; it cannot upgrade an AP or force SAE. The password is sent
to the selected phone as part of normal iAP2 Wi-Fi configuration. Do not put
the password on the command line, in a log, or in source control.

Example (PowerShell, with an already configured local credential directory):

```powershell
$secret = Read-Host 'Current WLAN WPA passphrase' -AsSecureString
$env:CATPLAY_LAN_WIFI_PASSWORD = [System.Net.NetworkCredential]::new('', $secret).Password
try {
    .\catplay-windows-receiver-cli.exe --live default WiFi 'Your SSID' --local-mfi-dir "$env:USERPROFILE\catplay-certs\mfi" --existing-lan
} finally {
    Remove-Item Env:CATPLAY_LAN_WIFI_PASSWORD -ErrorAction SilentlyContinue
}
```

Replace the illustrative interface and SSID with your actual values. An optional separate `--state-dir` retains CarPlay pairing identity,
but the infrastructure passphrase is not saved there. No AP, routes, firewall
or WLAN association are changed. The receiver stops the current transport when the configured WLAN fails
validation or its scoped addresses change. It can resume on the original
adapter after two matching samples, with a two-minute recovery limit (Orch PR #177). Requires the selected network to have usable IPv4 and
IPv6 link-local addresses; this is not a Bluetooth-free bootstrap.

Prior art: DiPlay Existing Wi-Fi / Same LAN (#223, released 2026-10-04):
https://github.com/shihabal3amri/DiPlay/blob/main/docs/EXISTING_WIFI.md

### Live playback diagnostics

The window title reports newly displayed decoded frames per elapsed second
(and the negotiated FPS when available), not redraws. Once per second stderr
reports decoded frames, window submissions, mean/max decode duration and
maximum presentation-deadline lateness before native submission. These are
application-level measurements, not monitor refresh or end-to-end latency.

The receiver also reports valid visible input frames and accepted queue frames
per second, queue depth, overflow and keyframe-wait deltas, and main/alternate
PCM short-read frames and callback lock misses per measurement interval.
Short reads count missing source PCM frames, not measured device underruns;
alternate/prompt streams may legitimately be idle. A busy source snapshot is
skipped rather than blocking audio, and the next successful sample covers the
actual elapsed interval. No media payload or credentials are logged.

Additional frame pacing diagnostics (`video_pacing` and `video_queue`) measure
signed presentation deadline lead at decoder submission, decoded-frame hold
time, application submission lateness, deviation from successive scheduled
presentation intervals, redraws and waiting ticks. The update-call duration
includes the window library's frame-rate limiter and is not display scanout
latency. The late-over-period count uses the most recently sampled negotiated
frame rate. Queue statistics report current encoded bytes, oldest residence,
timestamp span, mean popped-frame residence and lifetime peak. They distinguish
actual queuing delay from configured capacity; popped frames include packets
subsequently rejected by timestamp validation. These diagnostics do not change
frame pacing or queue admission.


### Remembered phone profiles

Existing-LAN mode with `--state-dir` stores named phone profiles in
`STATE_DIR/phone-profiles.json` and each phone's display/audio preferences in
`STATE_DIR/phone-profile-<id>.json`. Single-peer selections saved by earlier
versions (`selected_classic_peer`) migrate automatically along with existing
`desktop-settings.json` preferences (preserving the legacy file for rollback).
Startup re-enumerates paired Classic devices and verifies the exact Bluetooth
address and current Windows pairing before using a profile, without printing
the address or substituting another phone. If the active or requested phone is
unpaired or missing, explicit selection is required or launch fails closed.
WLAN passphrases and automatic microphone capture consent are never stored in
phone profiles.

The picker and `--list-paired-peers` default to phone-class devices reported by
Windows. This is a Bluetooth class heuristic, not proof of CarPlay compatibility.
For misclassified phones, use `--all-paired-peers` (or
`--list-paired-peers --all-paired-peers`). Use `--phone NAME` to launch a saved
named profile directly, `--choose-phone` (optionally with `--profile-name NAME`)
to select or name a paired phone (cancelling keeps the old selection), and
`--list-phone-profiles --state-dir DIR` to list saved names. `--forget-phone`
with live startup forgets the active profile and its per-phone preferences, then
requests a new selection; `--forget-phone --state-dir DIR` and
`--forget-profile NAME --state-dir DIR` remove the profile and its saved
preferences while leaving HomeKit pairing credentials and other profiles
intact. Native setup also exposes **Phone profile**, **Saved...**, and
**Forget phone**, and `launch-existing-lan.ps1` accepts `-ChoosePhone`,
`-ForgetPhone`, `-AllPairedPeers`, `-PhoneProfile`, and `-ProfileName`. Without
a state directory no phone profile is persisted.


#### Ordered startup preferences

In the stopped Windows control window, **Phone preferences...** configures
automatic startup selection: off (the existing remembered/manual selection),
first preferred profile only, or ordered fallback. Choose profiles in priority
order and finish the list. Cancelling does not save anything. **Saved...** shows
the Windows pairing snapshot, remembered selection and configured priority;
"paired" does not imply the phone is nearby or connected.

A typed or explicitly selected **Phone profile**, `--phone NAME`, or
`--choose-phone` overrides automatic selection. Clear the explicit profile
field to use ordered startup preferences. Fallback considers only saved
profiles in the configured list whose exact Classic identities can be freshly
verified. An absent or unverified preferred phone never authorizes an
unlisted peer. This policy selects at launch; it does not switch an active
session or fall back after a transport timeout. To switch today, stop the
receiver, select the desired profile and start again.

During idle operation, manual reconnect and trusted-LAN recovery, the pinned
profile is revalidated. A temporary Windows pairing-query failure stops the
transport and retries the same identity with 1, 2, 4, 8, then 10-second
backoff, for up to two minutes. A confirmed unpair, changed identity or missing
profile stops the receiver and requires explicit selection. No other profile
is automatically substituted, and pairing verification is not a reachability
probe.

For console setup while the receiver is stopped:
```text
catplay-windows-receiver-cli --set-phone-preferences --state-dir DIR off
catplay-windows-receiver-cli --set-phone-preferences --state-dir DIR auto "Personal iPhone"
catplay-windows-receiver-cli --set-phone-preferences --state-dir DIR fallback "Personal iPhone" "Work iPhone"
```

The profile store migrates version 1 to version 2 on the next write, with
automatic policy initially disabled. Older receivers cannot read a v2 store;
retain the original state backup if rollback to an older binary is required.
The ordered list stores stable profile IDs, not names or discovery order.



### Native persistent diagnostics

Live invocations automatically supervise the receiver in the same executable,
teeing its stdout/stderr to the console and local logs. stdin remains inherited
for explicit phone selection. Logs live in `STATE_DIR/logs` or
`%LOCALAPPDATA%/CatPlay/logs` (without a state directory). Eight 16 MiB files
are retained; locked/unavailable files may temporarily exceed retention. Lines
are labelled with Unix epoch milliseconds and their stream. The log contains
emitted text (not packet/media capture), with exact supplied WLAN passphrases
redacted. Review device/network identifiers before sharing. Oversize lines
are omitted. Disk failure falls back to console output. `--no-file-log`
disables supervision/logging. The supervisor and actual receiver have separate
PIDs; use the logged receiver PID for process-specific diagnostics.

### Logging presets

The projection settings (F1) include **Logging**: Normal (default, lifecycle,
warnings and errors), Diagnostic (media negotiation and periodic performance
statistics), or Trace (additional safe audio/input timing details). Changes
apply immediately without reconnecting; Save persists the selected preset.
The Receiver Laboratory still collects its in-process measurements at every
level. Rotating disk capture remains enabled at every level.

An explicit `CATPLAY_LOG_LEVEL=normal|diagnostic|trace` environment setting
overrides the saved preset; existing per-channel `CATPLAY_VIDEO_TRACE=1`,
`CATPLAY_AUDIO_TRACE=1`, `CATPLAY_DESKTOP_CONTROL_TRACE=1`, and
`CATPLAY_BT_DIAGNOSTICS=1` overrides remain available. Raw upstream protocol
packet dumps are deliberately not enabled by these presets: they can contain
personal metadata or authentication/network material.

The receiver **Logs** window is a single modeless viewer with its own
lifecycle, so setup and receiver controls stay usable while it is open. Its
level and component filters are display-only: they never change the producer
preset above. The search box and the editable component field re-filter the
retained ring on every keystroke (no blur or refocus needed); a component
value matches the exact category or a typed prefix such as `wifi_direct`.
Viewer filters persist across close/reopen and app restart in
`windows-log-viewer.json` next to `windows-setup.json`, while the receiver
preset remains in the per-phone/projection settings (or `CATPLAY_LOG_LEVEL`).

### Projection and setup controls

F1 opens the live settings overlay. The **Receiver setup** action brings the
persistent control window forward (or flashes its taskbar entry if Windows
restricts foreground activation). Stop the receiver there before changing
connection credentials or pairing choices; no second receiver is launched.
Resolution, FPS and aspect ratio are marked with an asterisk and require a
CarPlay reconnect. Physical display, window size and logging are independent
of that negotiation and apply immediately. F2 opens the Receiver Laboratory.
F10 opens a separate native Media window: previous, play/pause, next, local
playback volume and mute/restore. Mouse buttons or F7/F8/F9, Up/Down and M
work while this tool has focus. Phone commands require the current configured
projection and advertised media HID capability; a dispatched request does not
confirm the phone's playback state. Local volume is shared with F1 settings;
use Save settings to persist it.

Select **Physical display** in F1 settings to choose a connected Windows
monitor or automatic nearest-monitor behavior. Save settings remembers the
current windowed client size and desktop origin; fullscreen/minimized/maximized
geometry is not saved as a windowed position. Missing displays fall back to
an available monitor. Mixed-DPI and hotplug behavior requires native validation.

### Physical monitors and auxiliary CarPlay displays

The physical monitor preference moves the desktop receiver's existing projection window. The desktop receiver advertises one display UUID with matching HID descriptors and owns one screen generation, decode queue, and presentation window.

Apple documents navigation metadata for vehicle-rendered guidance and a separate CarPlay-supplied video stream for compatible instrument clusters. CarPlay Ultra extends this to coordinated rendering and vehicle integration across the driver's displays. The CarPlay Dashboard is a layout on the primary CarPlay display. [Apple WWDC23 vehicle systems](https://developer.apple.com/videos/play/wwdc2023/10150/) · [Apple WWDC24 architecture](https://developer.apple.com/videos/play/wwdc2024/10111/)

CatPlay's protocol layer already defines `ControllerFeature::AltScreen`, encodes auxiliary display properties in `Display`, and dispatches an alternate screen setup to `open_alt_screen` with the advertised UUID. The C2A bridge uses that hook to carry a negotiated stream. The desktop sink lacks the independent queue, decoder, display lifetime, and UUID routing required to use it. It leaves auxiliary display advertisement disabled. The UI's monitor selection requires no alternate-stream negotiation.

An end-to-end desktop implementation needs a pinned controller/phone capability trace confirming feature negotiation, both display UUIDs, and alternate setup, frame delivery and teardown. The auxiliary view should start output-only, with primary HID still bound to the primary display. Validation should exercise simultaneous streams and independent alternate teardown before any auxiliary display is advertised.

### Location capability and privacy

Apple documents vehicle GNSS and speed flowing to iPhone over iAP2, with iPhone combining vehicle data with its own sensors. The phone's `StartLocationInformation` requests particular accessory sentence types and minimum intervals. CatPlay's receiver session has start/stop handling and typed send events, but the USB and wireless gadget factories do not connect a source to those channels. Their identities therefore omit the location component. [Apple WWDC16 CarPlay Systems](https://developer.apple.com/videos/play/wwdc2016/722/?time=774) · [Apple Core Location accessory attribution](https://developer.apple.com/documentation/corelocation/cllocationsourceinformation/isproducedbyaccessory)

The transmitter's disabled location probe models the phone asking the head unit for vehicle data. It provides no evidence of a subscription for iPhone coordinates, speed, or heading. Apple documents iPhone-to-vehicle turn-by-turn guidance metadata as a separate capability. A device-time message likewise carries clock and zone information, with no position fix. A reverse GNSS path remains unverified.

A future source needs separate operator opt-in and permission, and may collect only during the session's active subscription. Windows requires requesting geolocation access in the foreground on the UI thread. Linux gpsd reports can omit position, time or velocity, and USB serial NMEA needs an explicitly chosen source and checksum validation. Source readiness, fresh valid fixes, requested sentence types and intervals, and cancellation on disconnect or permission revocation need verification with synthetic fixtures and an authorized bench session. Keep diagnostics limited to source and subscription state plus aggregate counters. [Microsoft geolocation permission](https://learn.microsoft.com/en-us/windows/apps/develop/maps-and-location/get-location) · [gpsd JSON protocol](https://gpsd.io/gpsd_json.html)


### Managed Wi-Fi Direct hotspot (experimental)

In setup, select **Managed Wi-Fi Direct hotspot** to use a Windows-owned
legacy AP rather than an already-connected WLAN. Use interface `auto`
(recommended), or a specific Wi-Fi Direct virtual adapter, and enter the
hotspot SSID. Stop Windows Mobile Hotspot and other active Wi-Fi Direct
groups first. Leave the password blank to generate/reuse the private
receiver-state WPA passphrase, or provide an 8–63 printable ASCII
passphrase. The existing-LAN password and phone-picker options are not
used in hotspot mode. Switching modes resets the interface/SSID inputs;
use Detect Wi-Fi on returning to existing LAN. An explicit adapter
selector (GUID or exact virtual-adapter name) is validated read-only
against the enumerated Wi-Fi Direct virtual adapters during readiness
and the Start preflight, so a typo fails before anything starts; `auto`
needs no pre-enumerated adapter. Check readiness only inspects local
prerequisites, never starts the AP; actual adapter, channel, legacy
iPhone association and reconnect remain hardware gates.

CLI equivalent: `--live default auto CatPlay --local-mfi-dir DIR --state-dir DIR --wifi-direct`.
The AP is owned by the receiver worker, retained during transport
reconnect and explicitly stopped after the transport shuts down.
If the virtual adapter cannot be uniquely identified, or its scoped
addresses change, the receiver fails closed. Teardown uncertainty is
reported, not silently treated as success. This mode is experimental;
native radio behaviour is not established by offline tests.
