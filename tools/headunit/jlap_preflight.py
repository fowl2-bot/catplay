#!/usr/bin/env python3
"""Read-only preliminary head-unit readiness, no secrets or config changes."""
import ipaddress
import json
import os
import re
import subprocess
import sys

def run(*args):
    return subprocess.check_output(args, text=True, timeout=10, env={**os.environ, "LC_ALL": "C"}).strip()

def channel_allowed(phy_info, channel):
    matches = re.findall(r"^\s*\*\s+\d+(?:\.\d+)? MHz \[(\d+)\] (.*)$", phy_info, re.MULTILINE)
    return any(int(number) == channel and not any(flag in flags.lower().replace("-", " ")
        for flag in ("disabled", "no ir", "radar detection", "passive")) for number, flags in matches)

def subnet_clear(routes, subnet):
    return not any(ipaddress.ip_network(route["dst"], strict=False).overlaps(subnet)
        for route in routes if route.get("dst") not in (None, "default"))

def main():
    if run("hostname") != "jLap":
        print("FAIL: expected jLap")
        return 1
    state = run("nmcli", "-g", "GENERAL.STATE,GENERAL.NM-MANAGED,WIFI-PROPERTIES.AP", "device", "show", "wlp2s0").splitlines()
    routes = json.loads(run("ip", "-j", "-4", "route", "show", "default"))
    listeners = run("ss", "-H", "-lnt").splitlines()
    all_routes = json.loads(run("ip", "-j", "-4", "route", "show", "table", "all"))
    phy = run("iw", "phy", os.path.basename(os.path.realpath("/sys/class/net/wlp2s0/phy80211")), "info")
    tests = {
        "AP supported and managed, Wi-Fi disconnected": len(state) == 3 and state[0].split()[0] == "30" and state[1:] == ["yes", "yes"],
        "Ethernet default route": bool(routes) and all(r.get("dev") == "eno1" for r in routes),
        "Receiver port 5000 unoccupied": not any(line.split()[3].endswith(":5000") for line in listeners if len(line.split()) > 3),
        "Channel 6 permits standalone AP initiation": channel_allowed(phy, 6),
        "Candidate subnet does not overlap existing IPv4 routes": subnet_clear(all_routes, ipaddress.ip_network("10.42.77.0/24")),
        "Bluetooth controller exists": os.path.exists("/sys/class/bluetooth/hci0"),
    }
    for name, passed in tests.items():
        print(("PASS: " if passed else "FAIL: ") + name)
    return 0 if all(tests.values()) else 1

if __name__ == "__main__":
    try:
        sys.exit(main())
    except (subprocess.SubprocessError, OSError, ValueError, IndexError):
        print("FAIL: read-only probe incomplete")
        sys.exit(1)
