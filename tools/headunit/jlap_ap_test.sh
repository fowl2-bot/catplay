#!/usr/bin/env bash
# Bounded AP-only or full receiver lab test. Root; explicit live approval.
set -euo pipefail
export LC_ALL=C
umask 077
iface=wlp2s0
profile=catplay-lab-447
ssid=CatPlay-Lab
table=catplay_lab_447
receiver_mode=0
receiver_pid=
bluez_inhibited=0
pairing_created=0
pairing_dir=/run/catplay-lab-pairing-447
if [[ $# == 3 && $1 == --receiver ]]; then
    receiver_mode=1
    receiver_binary=$2
    bond_dir=$3
elif [[ $# != 0 ]]; then
    echo "Usage: jlap_ap_test.sh [--receiver BINARY PRIVATE_BOND_DIR]"
    exit 2
fi
[[ $(id -u) == 0 && $(hostname) == jLap ]]
for cmd in nmcli nft iw ip ss sysctl python3 install mktemp grep; do command -v "$cmd" >/dev/null || exit 1; done
[[ -x /usr/sbin/dnsmasq ]]
if (( receiver_mode )); then
    for cmd in systemctl bluetoothctl timeout pgrep stat; do command -v "$cmd" >/dev/null || exit 1; done
    [[ -x "$receiver_binary" && "$receiver_binary" == /* ]]
    [[ "$bond_dir" == /* && -d "$bond_dir" && ! -L "$bond_dir" ]]
    [[ $(stat -c '%u:%a' "$bond_dir") == 0:700 ]]
    [[ $(systemctl is-active bluetooth.service) == active ]]
    [[ $(systemctl is-enabled bluetooth.service) == enabled ]]
    [[ -z $(bluetoothctl devices Connected) ]]
    [[ ! -e "$pairing_dir" ]]
    [[ $(sysctl -n net.ipv4.ip_local_port_range | tr '\t' ' ') == '32768 60999' ]]
    signer=$(ss -H -lnt 'sport = :19002' | awk '{print $4}')
    [[ "$signer" == 127.0.0.1:19002 ]]
    # Always use a fresh random WPA key for full receiver tests.
    unset CATPLAY_AP_TEST_PSK
fi
python3 "$(dirname "$0")/jlap_preflight.py"
[[ $(nmcli -g GENERAL.STATE device show "$iface" | cut -d' ' -f1) == 30 ]]
[[ $(sysctl -n net.ipv4.ip_forward) == 0 && $(sysctl -n net.ipv6.conf.all.forwarding) == 0 ]]
if nmcli -g NAME connection show | grep -Fxq "$profile"; then echo "Profile collision"; exit 1; fi
if nft list table inet "$table" >/dev/null 2>&1; then echo "Firewall table collision"; exit 1; fi
if ss -H -lun 'sport = :67' | grep -q .; then echo 'DHCP port already occupied'; exit 1; fi
before4=$(ip -4 route show default)
before6=$(ip -6 route show default)
[[ "$before4" == *" dev eno1 "* ]]
uuid=$(cat /proc/sys/kernel/random/uuid)
keyfile="/run/NetworkManager/system-connections/$profile.nmconnection"
[[ ! -e "$keyfile" ]]
dir=$(mktemp -d /run/catplay-ap447.XXXXXXXX)
firewall=0
installed=0
dhcp=
cleanup() {
    rc=$?
    trap - EXIT
    set +e
    if [[ -n "$receiver_pid" ]]; then
        kill -INT "$receiver_pid" 2>/dev/null
        wait "$receiver_pid" 2>/dev/null
    fi
    if (( pairing_created )); then rm -rf -- "$pairing_dir" || rc=1; fi
    if (( bluez_inhibited )); then
        systemctl unmask --runtime bluetooth.service >/dev/null 2>&1 || rc=1
        systemctl start bluetooth.service || rc=1
        [[ $(systemctl is-active bluetooth.service) == active ]] || rc=1
        [[ $(systemctl is-enabled bluetooth.service) == enabled ]] || rc=1
    fi
    if [[ -n "$dhcp" ]]; then kill "$dhcp" 2>/dev/null; wait "$dhcp" 2>/dev/null; fi
    if (( installed )); then
        nmcli --wait 15 connection down uuid "$uuid" >/dev/null 2>&1
        nmcli --wait 15 connection delete uuid "$uuid" >/dev/null 2>&1
        rm -f -- "$keyfile" || rc=1
    fi
    state=$(nmcli -g GENERAL.STATE device show "$iface") || rc=1
    if [[ ${state%% *} != 30 ]]; then
        echo "ROLLBACK_INCOMPLETE: Wi-Fi not disconnected; retaining isolation firewall"
        rc=1
    elif (( firewall )); then
        nft delete table inet "$table" || rc=1
    fi
    profiles=$(nmcli -g UUID connection show) || rc=1
    if grep -Fxq "$uuid" <<<"$profiles"; then echo "ROLLBACK_INCOMPLETE: temporary profile remains"; rc=1; fi
    rm -rf -- "$dir" || rc=1
    [[ ! -e "$keyfile" && ! -e "$dir" ]] || rc=1
    [[ $(ip -4 route show default) == "$before4" && $(ip -6 route show default) == "$before6" ]] || rc=1
    if (( rc == 0 )); then echo "ROLLBACK_OK"; else echo "TEST_FAILED_OR_ROLLBACK_INCOMPLETE"; fi
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
# Restrict access before any AP traffic. AP-only test: DHCP and IPv6 neighbour discovery.
cat > "$dir/firewall.nft" <<'NFT'
table inet catplay_lab_447 {
  chain input {
    type filter hook input priority -10; policy accept;
    iifname "wlp2s0" udp sport 68 udp dport 67 accept
    iifname "wlp2s0" icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept
    iifname "wlp2s0" counter drop
  }
  chain forward {
    type filter hook forward priority -10; policy accept;
    iifname "wlp2s0" counter drop
    oifname "wlp2s0" counter drop
  }
}
NFT
if (( receiver_mode )); then
    # Media listeners are negotiated dynamically and bind the AP address.
    # Do not admit wildcard listeners in the host ephemeral range.
    python3 - "$dir/firewall.nft" <<'PY2'
from pathlib import Path
import sys
p = Path(sys.argv[1])
data = p.read_text()
rules = """    iifname "wlp2s0" ip daddr 224.0.0.251 udp dport 5353 counter accept
    iifname "wlp2s0" ip6 daddr ff02::fb udp dport 5353 counter accept
    iifname "wlp2s0" ip daddr 10.42.77.1 udp sport 5353 udp dport 5353 counter accept
    iifname "wlp2s0" ip6 daddr fe80::/10 udp sport 5353 udp dport 5353 counter accept
    iifname "wlp2s0" ip daddr 10.42.77.1 tcp dport 5000 counter accept
    iifname "wlp2s0" ip6 daddr fe80::/10 tcp dport 5000 counter accept
    iifname "wlp2s0" ip daddr 10.42.77.1 tcp dport 32768-60999 socket wildcard 0 accept
    iifname "wlp2s0" ip daddr 10.42.77.1 udp dport 32768-60999 socket wildcard 0 accept
    iifname "wlp2s0" ip6 daddr fe80::/10 tcp dport 32768-60999 socket wildcard 0 accept
    iifname "wlp2s0" ip6 daddr fe80::/10 udp dport 32768-60999 socket wildcard 0 accept
"""
p.write_text(data.replace('    iifname "wlp2s0" counter drop', rules + '    iifname "wlp2s0" counter drop', 1))
PY2
fi
nft -c -f "$dir/firewall.nft"
nft -f "$dir/firewall.nft"
firewall=1
# Generate the actual passphrase in private runtime storage; never print it.
nmcli --offline connection add type wifi ifname "$iface" con-name "$profile" autoconnect no ssid "$ssid" -- connection.uuid "$uuid" 802-11-wireless.mode ap 802-11-wireless.band bg 802-11-wireless.channel 6 802-11-wireless-security.key-mgmt wpa-psk 802-11-wireless-security.proto rsn 802-11-wireless-security.pairwise ccmp 802-11-wireless-security.group ccmp ipv4.method manual ipv4.addresses 10.42.77.1/24 ipv4.never-default yes ipv6.method link-local ipv6.never-default yes > "$dir/profile"
python3 - "$dir/profile" <<'PY2'
from pathlib import Path
import os
import secrets
import sys
p = Path(sys.argv[1])
data = p.read_text()
assert "[wifi-security]\n" in data
password = os.environ.get("CATPLAY_AP_TEST_PSK") or secrets.token_hex(16)
assert 8 <= len(password) <= 63 and password.isascii() and password.isalnum()
p.write_text(data.replace("[wifi-security]\n", "[wifi-security]\npsk=" + password + "\n", 1))
PY2
installed=1
install -m 600 "$dir/profile" "$keyfile"
nmcli --wait 15 connection load "$keyfile" >/dev/null
nmcli --wait 30 connection up uuid "$uuid" ifname "$iface" >/dev/null
[[ $(ip -4 route show default) == "$before4" && $(ip -6 route show default) == "$before6" ]]
[[ $(sysctl -n net.ipv4.ip_forward) == 0 && $(sysctl -n net.ipv6.conf.all.forwarding) == 0 ]]
ip -4 -o addr show dev "$iface" | grep -q '10\.42\.77\.1/24'
radio=$(iw dev "$iface" info)
grep -Eq '^[[:space:]]*type AP$' <<<"$radio"
grep -Eq '^[[:space:]]*channel 6 \(2437 MHz\)' <<<"$radio"
echo "AP_MODE_AND_CHANNEL_VERIFIED"
cat > "$dir/dnsmasq.conf" <<EOF
port=0
interface=$iface
bind-interfaces
dhcp-authoritative
dhcp-range=10.42.77.10,10.42.77.20,255.255.255.0,5m
dhcp-option=3
dhcp-option=6
dhcp-leasefile=$dir/leases
EOF
/usr/sbin/dnsmasq --test --conf-file="$dir/dnsmasq.conf"
/usr/sbin/dnsmasq --keep-in-foreground --conf-file="$dir/dnsmasq.conf" >"$dir/dhcp.log" 2>&1 &
dhcp=$!
sleep 1
kill -0 "$dhcp"
if (( receiver_mode )); then
    bluez_inhibited=1
    systemctl mask --runtime --now bluetooth.service >/dev/null
    if pgrep -x bluetoothd >/dev/null; then echo "Bluetooth manager still running"; exit 1; fi
    # Read only the newly-generated lab profile inside the local process. Never log it.
    CATPLAY_LAB_WIFI_PASSWORD=$(python3 - "$dir/profile" <<'PY2'
import configparser
import sys
p = configparser.ConfigParser(interpolation=None)
p.read(sys.argv[1])
print(p["wifi-security"]["psk"])
PY2
)
    export CATPLAY_LAB_WIFI_PASSWORD
    mkdir -m 700 "$pairing_dir"
    pairing_created=1
    export CATPLAY_LAB_PAIRING_DIR="$pairing_dir"
    export CATPLAY_BT_BACKEND=kernel
    export CATPLAY_BT_STATE_DIR="$bond_dir"
    export RUST_LOG=off
    timeout --signal=INT --kill-after=8 110 "$receiver_binary" --live hci0 "$iface" "$ssid" 127.0.0.1:19002 >"$dir/receiver.log" 2>&1 &
    receiver_pid=$!
    unset CATPLAY_LAB_WIFI_PASSWORD
    echo "RECEIVER_STARTED: existing bond, 2.4 GHz channel 6, bounded 110-second run"
else
    echo "AP_READY: CatPlay-Lab, 2.4 GHz channel 6; 180-second window"
fi
frames_seen=0
for ((n=0;n<36;n++)); do
    kill -0 "$dhcp"
    stations=$(iw dev "$iface" station dump | grep -c '^Station ' || :)
    leases=0
    if [[ -f "$dir/leases" ]]; then leases=$(wc -l < "$dir/leases"); fi
    printf 'STATIONS=%s LEASES=%s\n' "$stations" "$leases"
    if (( receiver_mode )); then
        grep -qx 'MFi certificate available (not logged)' "$dir/receiver.log" && echo "MFI_CERTIFICATE_AVAILABLE"
        grep -E '^RECEIVER_PHASE=[a-z_]+$' "$dir/receiver.log" | tail -1 || :
        grep -E '^PAIRING_(WINDOW_OPEN|CONFIRMATION_PENDING|REQUEST_EXPIRED|DECISION_ACCEPTED=(true|false))$' "$dir/receiver.log" | tail -1 || :
        grep -qx 'screen stream opened' "$dir/receiver.log" && echo "SCREEN_STREAM_OPENED"
        if grep -Eq '^frames=[0-9]+ dimensions=[0-9]+x[0-9]+$' "$dir/receiver.log"; then
            grep -E '^frames=[0-9]+ dimensions=[0-9]+x[0-9]+$' "$dir/receiver.log" | tail -1
            frames_seen=1
        fi
        if ! kill -0 "$receiver_pid" 2>/dev/null; then
            if wait "$receiver_pid"; then receiver_rc=0; else receiver_rc=$?; fi
            receiver_pid=
            echo "RECEIVER_EXIT=$receiver_rc"
            break
        fi
    fi
    sleep 5
done
if (( receiver_mode && ! frames_seen )); then echo "NO_VIDEO_FRAMES_OBSERVED"; exit 1; fi
