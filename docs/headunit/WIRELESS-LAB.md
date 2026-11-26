# Wireless laptop receiver — ISSUE-334

Goal: iPhone connects directly to a laptop running CatPlay's existing `CarPlayWirelessGadget`; only MFi requests go via a private tunnel to an existing authentication backend. No USB reversal is required. This is separate from physical dongle/vehicle testing.

## Offline prototype

`cargo test --locked -p catplay_carplay_rx_gadget --example wireless_headunit` checks the loopback-only signer endpoint policy. `cargo build --locked -p catplay_carplay_rx_gadget --example wireless_headunit` builds the headless prototype. Neither command should run the live receiver. It announces a single display and counts encoded frames without saving them; no decoder, input, audio or persistent pairing yet. Do not mistake a frame counter for a complete head unit.

## Live prerequisites (separate reviewed hardware gate)

- Linux with BlueZ and usable BR/EDR controller, a preconfigured WPA AP with working IP and IPv6 multicast on its Linux interface. The example does not configure radios or routes itself.
- An approved exclusive dongle MFi backend. The existing remote signer TCP protocol does not authenticate or encrypt peers; keep it bound privately and use an authenticated private tunnel ending on laptop loopback. Never expose a general-purpose signing service. Do not extract keys or change firmware for this prototype.
- Set `CATPLAY_LAB_WIFI_PASSWORD` privately. After approval, launch `wireless_headunit --live hci0 wlan0 LAB_SSID 127.0.0.1:9000` with the actual interfaces and tunnel. The example checks the certificate is nonempty before starting radio activity, then reports stream opening/frame counts. Stop with Ctrl-C. HomeKit identity is ephemeral for this prototype.
- Check certificate availability, Bluetooth discovery, Wi-Fi join, AirPlay setup, and first encoded frames separately. No assumption that a successful certificate read proves valid challenge responses or iPhone acceptance.

## Observed on Dell Latitude 5289

Windows exposes Intel AC8265 and Intel Bluetooth, Wi-Fi Direct virtual adapters, but legacy hosted network support is reported as No. WSL currently exposes only eth0 and lo, no native Bluetooth/WLAN class devices. Native Linux or a dedicated radio passed through to Linux is a likely path; test capability before any reboot or network reconfiguration. Cargo/rustc not on current WSL or DawnHA shell PATH. Compilation and live phone interoperability remain unverified.
