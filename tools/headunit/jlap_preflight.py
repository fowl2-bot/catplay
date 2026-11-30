#!/usr/bin/env python3
"""Read-only preliminary head-unit readiness, no secrets or config changes."""
import json
import subprocess
import sys

def run(*args):
    return subprocess.check_output(args, text=True).strip()

def main():
    if run("hostname") != "jLap":
        print("FAIL: expected jLap")
        return 1
    state = run("nmcli", "-g", "GENERAL.STATE,GENERAL.NM-MANAGED,WIFI-PROPERTIES.AP", "device", "show", "wlp2s0").splitlines()
    routes = json.loads(run("ip", "-j", "-4", "route", "show", "default"))
    listeners = run("ss", "-H", "-lnt").splitlines()
    tests = {
        "AP supported and managed, Wi-Fi disconnected": len(state) == 3 and state[0].split()[0] == "30" and state[1:] == ["yes", "yes"],
        "Ethernet default route": bool(routes) and all(r.get("dev") == "eno1" for r in routes),
        "Receiver port 5000 unoccupied": not any(line.split()[3].endswith(":5000") for line in listeners if len(line.split()) > 3),
        "Bluetooth controller exists": __import__("os").path.exists("/sys/class/bluetooth/hci0"),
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
