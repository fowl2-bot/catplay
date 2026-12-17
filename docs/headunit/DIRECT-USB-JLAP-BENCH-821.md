# Direct USB host bench: jLap (#821)

Scope: the merged experimental receiver (#779 / PR #379) and subsequent
hardening (#822 / PR #392). This is a controlled single-phone lab test,
not a production installer. No changes to the car-facing dongle.

## Verified offline, 2026-12-08

- jLap: x86_64, Ubuntu 26.04, kernel 7.0.0-44-generic, glibc 2.43.
  Stock cdc_ncm includes Apple Private/Tethering quirks; actual carrier
  behavior and notification 0x2b on the target iPhone are not known.
- System usbmuxd 1.1.1-7 lacks the device mode setting; service inactive
  and default socket absent at inspection. No Apple USB attachment.
- Pinned upstream usbmuxd at 78a75a31a6c016782a7aeb82cc14b331a7adbc83,
  built locally with --without-systemd --without-udev --without-preflight.
  Binary: ~/catplay-821-usbmuxd.j7Juw8/src/usbmuxd
  SHA256: 5b6c8e583a5fabbfb86070e431771cc865bcb678620cd54359f600bd9ea98faf.
  Help/version and USBMUXD_DEFAULT_DEVICE_MODE verified. Not started.
- Candidate CatPlay probe at ~/catplay-821-bench/wired_host_probe-4d7f8316
  from PR #392 (43 library tests + 1 example test; checksum verified;
  --help runs). That binary predates #821 and only supports the default
  mux socket. Rebuild from current main before the bench (below).
- libimobiledevice-utils 1.4.0 and libtatsu0 installed; idevicepair help
  and libusbmuxd USBMUXD_SOCKET_ADDRESS support verified. No pairing
  records were read or copied. No /var/lib/lockdown directory at inspection.
- Source audit: upstream usb.c uses mode 4 as a requested vendor mode,
  not a guarantee that the active configuration will be 6. Its configuration
  selection can detach kernel drivers if switching configuration. Do not
  treat a custom socket as isolation of the underlying USB bus.

## Offline consolidation on jLap (no hardware)

Current main includes #821's explicit --mux-socket support; the example's
argument tests reject relative, TCP, parent-directory and root paths.
Rebuild the candidate from the merged main SHA before the bench, using the
repository's pinned offline environment:

```sh
cargo build --locked --offline -p catplay_carplay_rx_gadget \
  --features usb-host-system-mux --example wired_host_probe
sha256sum target/debug/examples/wired_host_probe
target/debug/examples/wired_host_probe --help
cargo test --locked --offline -p catplay_carplay_rx_gadget \
  --features usb-host-system-mux --example wired_host_probe
```

Record the main SHA, binary SHA256 and --help output in the bench log.
This step starts no daemon, changes no service or USB state and attaches
no phone.

## Before live test

1. Obtain explicit operator approval for one attached/unlocked test iPhone.
   Disconnect unrelated Apple USB devices. Record original service state,
   USB descriptors, kernel module and network configuration without serials
   or private key contents in shared logs.
2. Inspect the distro's udev activation rules for the original daemon.
   Prevent concurrent daemon ownership during the approved test using a
   reversible, runtime-only service control if necessary; record and
   restore original state. Do not install a new system daemon, change
   persistent udev rules, or disable general USB networking.
3. Create a dedicated private, mode-0700 bench directory owned by the
   operator (including a private pairing store and local Unix socket).
   Upstream chmods its socket 0666 and may chmod its config directory 02775;
   therefore the outer private directory is essential. Use explicit -S,
   -P and -C paths, never TCP, the default socket or the system pairing
   store. Run in foreground; use the minimum USB privileges necessary.
   Select mode 4 explicitly only after approval. A custom socket does
   not prevent the daemon from enumerating other Apple devices.
4. Observe resulting actual descriptors and active configuration, USB
   mux interface, AV NCM control interface, driver, ifindex, carrier and
   IPv6 readiness. Re-read bus/device addresses after reenumeration.
   Abort if the selected function is not configuration 6 with kernel
   cdc_ncm, or if device identity changes unexpectedly. Do not force
   a kernel driver bind, change carrier or guess an interface.
5. Use the private Unix socket through USBMUXD_SOCKET_ADDRESS for the
   explicitly selected iPhone and normal idevicepair trust workflow.
   Confirm the environment-variable format locally before using it.
   The operator must approve the phone's Trust prompt. Keep pairing
   records private. Do not copy the system pairing store, bypass trust,
   or use an unverified credential. Verify the daemon advertises the
   intended device exactly once.
6. Use the authorized MFi backend through a private authenticated tunnel
   with a loopback endpoint (see WIRELESS-LAB.md); never log certificates
   or keys. Do not start a signer session before the phone and NCM
   association are verified.

## First projection attempt

Use the rebuilt example with --mux-socket pointing at the private daemon.
Run --probe first (sysfs only). Then --live with the actual decimal AV NCM
control interface, separately observed advertised USB interface, explicit
port and loopback signer endpoint. Expect MFI_AVAILABLE,
CARKIT_AUTHENTICATED, SCREEN_OPEN, and FRAMES diagnostics. A successful TLS
session alone does not establish working projection.

Capture timestamps and phase/failure categories, not raw pairing, MFi,
iAP2 or media contents. In particular establish actual 0x4300 wired
availability and usb_transport_identifier behavior, and whether the
stock NCM driver raises carrier without a patch. If not, stop and
investigate; do not apply a driver workaround by default.

Test Ctrl-C and unplug separately after a successful first frame. Verify
listener closes and no process retains the USB attachment. End the
private daemon, restore any temporary system-service controls, and
confirm original system service/configuration state. Keep the isolated
pairing store only for the agreed subsequent bench work. Report
unverified steps rather than infer success.

## Remaining questions

Graceful StopSession/close_notify is distinct from the current
drop-based transport cleanup. Do not change the shared iAP2 shutdown
semantics just to add it; expose an owned-stream close path, preserve
service-before-lockdown ordering, and bound cleanup. Wire-format and
peer behavior require a controlled test. Real desktop presentation is
a later step; this probe counts encoded frames only.
