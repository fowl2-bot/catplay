#!/usr/bin/env bash
# Bounded AP-only lab test. No Bluetooth or signer actions. Root; explicit live approval.
set -euo pipefail
export LC_ALL=C
umask 077
iface=wlp2s0
profile=catplay-lab-447
ssid=CatPlay-Lab
table=catplay_lab_447
[[ $(id -u) == 0 && $(hostname) == jLap ]]
for cmd in nmcli nft iw ip ss sysctl python3 install mktemp grep; do command -v "$cmd" >/dev/null || exit 1; done
[[ -x /usr/sbin/dnsmasq ]]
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
echo "AP_READY: CatPlay-Lab, 2.4 GHz channel 6; 180-second window"
for ((n=0;n<36;n++)); do
    kill -0 "$dhcp"
    # Only count active associations and leases; never print device identifiers.
    stations=$(iw dev "$iface" station dump | grep -c '^Station ' || :)
    leases=0
    if [[ -f "$dir/leases" ]]; then leases=$(wc -l < "$dir/leases"); fi
    printf 'STATIONS=%s LEASES=%s\n' "$stations" "$leases"
    sleep 5
done
