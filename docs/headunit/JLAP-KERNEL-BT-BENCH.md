# jLap full wireless receiver — issue #447

This is an offline preparation for issue #336, not authorization to start a live receiver. Coordinate with #433 (MFi hardware and transport) and #439 (kernel Bluetooth bench). Keep genuine authentication in the existing supported backend; never inspect or export bond records, signing material or private passphrases.

## Verified baseline

- Runtime 0546176c08d893ae88924aeae6a9d014f1aae3fa built natively on jLap.
- The receiver creates BluetoothManager::new(false, true, true, ...) and calls start_with_alias. The existing manager selects the kernel controller when CATPLAY_BT_BACKEND=kernel, without BlueZ fallback.
- #439 demonstrated inbound RFCOMM callbacks after numeric comparison and after restarting with the same private bond store, BlueZ stopped. The harness closed the stream intentionally; it did not exercise the iAP2 protocol or MFi.
- The headless example has no interactive pairing UI. Start with the existing confirmed test bond, using its private directory directly through the controller API. If pairing becomes necessary, stop the receiver and arrange a separately approved local confirmation path.
- jLap: hci0; wlp2s0 disconnected and NetworkManager-managed, AP mode supported; eno1 Ethernet supplies the default route; dnsmasq installed, NM 1.54.3. Country 00 regulatory domain, so do not assume 5 GHz AP channels are permitted. No AP has been activated or tested.

## Live gate and test order

1. Resolve #336 prerequisites: signer topology and transport reviewed and independently verified; user approves this exact live test; coordinate #433/NAND and take exclusive reservations for the relevant radios/device/build host. Confirm no active Bluetooth or WLAN client sessions and current Ethernet management connectivity.
2. Use a new temporary NetworkManager AP profile exclusively on wlp2s0. Select WPA2-PSK/CCMP, non-DFS legal 2.4 GHz channel (start with channel 6 if permitted), no bridge to Ethernet, no default route. Use a non-overlapping dedicated subnet (candidate 10.42.77.0/24; verify routes first), static AP address .1 and dedicated DHCP service bound only to this interface. Keep IPv6 link-local and multicast; no IPv6 default route or router advertisement. Avoid NM shared mode by default because it may enable forwarding/NAT; use isolated manual IPv4 and interface-scoped DHCP instead. If the phone requires internet, treat that as a separate design decision, not an automatic network change.
3. Generate/store an ephemeral WPA passphrase privately on the laptop, never in logs or chat. Configure the same SSID and password in the receiver's existing private input mechanism; do not print environment, full NM profile, or raw packet payloads. Before activation arrange rollback of only the new profile and DHCP service, including interruption/time limit; do not restart NetworkManager or modify existing profiles, routes or firewall globally.
4. Verify AP running, expected interface address, IPv6 link-local non-tentative, multicast capability, Ethernet default route unchanged and SSH reachable. Validate DHCP on the AP only. The receiver waits for interface RUNNING and stable IPv6 multicast before starting the AirPlay listener on TCP 5000.
5. Verify approved private signer tunnel ends on laptop loopback and the backend is genuine, available and restricted to this test. Do not substitute a mock for the live run.
6. With Bluetooth service temporarily inhibited and no other radio manager, run the reviewed native wireless_headunit example with CATPLAY_BT_BACKEND=kernel and CATPLAY_BT_STATE_DIR pointing to the existing private service-owned directory. Keep the receiver alias/SSID consistent with the lab setup; no code or bond contents in logs. Keep the launch bounded and restore BlueZ even if startup fails. The example itself reads CATPLAY_LAB_WIFI_PASSWORD and requires a numeric loopback signer endpoint.
7. Observe separately: Bluetooth reconnect (no pairing prompt), iAP2 session progress, genuine MFi authentication result, Wi-Fi association/DHCP, Bonjour and RTSP setup, first encoded frames. Headless example counts frames; it does not render a screen or support full audio/input. A successful Bluetooth callback alone is not a successful CarPlay session.
8. Shut down receiver, restore original BlueZ state, stop private tunnel/DHCP and deactivate/delete only the temporary profile. Verify the original default route, SSH and service states. Keep bond contents private; user may later choose to forget the bench pairing.

## Read-only preflight

Run `python3 tools/headunit/jlap_preflight.py` on jLap. It checks supported AP mode, disconnected Wi-Fi, Ethernet default, and port occupancy without inspecting any network credentials or changing the host. This is a preliminary readiness check, not the live gate.

## 5 GHz and offline profile validation

Read-only jLap evidence: Intel Wireless-AC 7265 (8086:095a), iwlwifi, phy0 self-managed AU regulatory domain (global 00 is not the effective PHY domain). Channels 36–48 and 149–165 have no-IR; 52–144 additionally have radar detection. Supported interface combinations include a managed station and AP on one channel, but do not establish regulatory permission to initiate a 5 GHz AP. The upstream iwlwifi documentation (https://wireless.docs.kernel.org/en/latest/en/users/drivers/iwlwifi.html) explicitly describes 2.4 GHz AP support and the 5 GHz limitation from location-aware regulatory (LAR) restrictions. Do not override the regulatory domain/driver to force transmission. Channel 6 has no no-IR flag and is the initial candidate. A separately supported AP-capable 5 GHz adapter is an alternative if necessary.

On jLap, NetworkManager 1.54.3 accepted an offline profile with AP mode, band bg, channel 6, WPA-PSK/RSN/CCMP, static 10.42.77.1/24, ipv4.never-default=true and ipv6.method=link-local. No credentials were supplied and no connection was installed. Candidate subnet has no overlap with currently reported routes (including non-main tables). Dnsmasq 2.92 accepted a syntax-only interface-scoped configuration with port=0, bind-interfaces, DHCP range .10–.20, five-minute lease and empty router/DNS options. This confirms syntax, not actual AP activation, DHCP, routing isolation or iPhone association.

## AP-only activation test (separate from full receiver)

The operator requested a 2.4 GHz AP test independently of MFi. Before that bounded test, use the reviewed `jlap_ap_test.sh` with exclusive WLAN/host reservations. It requires IPv4/IPv6 forwarding disabled, validates original default routes, installs a temporary nftables table dropping all forwarding and AP-to-host traffic except DHCP and IPv6 neighbour discovery, then creates a private runtime-only NM profile and runs dedicated DHCP. It does not open TCP 5000 or mDNS yet; a full receiver run needs a separate approved interface-scoped policy. The phone can use the local NetworkManager Wi-Fi password display on jLap; never send the generated passphrase to chat. The script reports only counts, and rolls back its own profile, DHCP and firewall on normal exit/signals. A forced SIGKILL or host crash needs explicit recovery verification; leave firewall in place if AP teardown fails. Do not run before independent review of the current script and preflight. Preflight now derives the PHY, sets a predictable locale and subprocess timeout, and checks channel 6, route overlap, TCP 5000, AP management, Ethernet and controller presence. IPv6 link-local and multicast readiness for CarPlay are still runtime gates, not preflight proof.

Receiver-mode ingress is limited to the AP's IPv4 address, IPv6 link-local
traffic and the mDNS multicast groups. The raw Bonjour backend deliberately
binds wildcard UDP port 5353 with SO_BINDTODEVICE; do not apply a
non-wildcard-only socket rule to multicast. An existing system mDNS responder
may also receive legitimate link-local discovery traffic on this interface;
the lab firewall does not isolate individual multicast recipients. For
stronger isolation, use a dedicated network namespace or coordinate excluding
the AP from the system responder. Never expose unrelated host listeners or
forward traffic. Counters on mDNS and TCP 5000 rules aid the next live test.
