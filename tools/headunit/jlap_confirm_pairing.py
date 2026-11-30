#!/usr/bin/env python3
"""Run on jLap's local interactive terminal, not through a captured/logged shell."""
import os
from pathlib import Path
import re
import sys
import time

DIRECTORY = Path("/run/catplay-lab-pairing-447")

def main():
    if os.geteuid() != 0 or not sys.stdin.isatty() or not sys.stdout.isatty():
        raise SystemExit("Run as root on an interactive local terminal.")
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        try:
            request = (DIRECTORY / "request").read_text().strip()
        except FileNotFoundError:
            time.sleep(0.2)
            continue
        match = re.fullmatch(r"(\d+) (\d{6})", request)
        if not match:
            raise SystemExit("Invalid request.")
        sequence, code = match.groups()
        print(f"Compare with the iPhone: {code}")
        answer = input("Enter the six digits shown on your iPhone (or 'reject'): ").strip()
        if (DIRECTORY / "request").read_text().strip() != request:
            raise SystemExit("Request changed or expired; no decision sent.")
        response = f"accept {sequence} {answer}\n" if answer == code else "reject\n"
        # Root-owned fresh directory; publish atomically so the receiver never reads partial input.
        temp = DIRECTORY / "response.operator"
        with os.fdopen(os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as out:
            out.write(response)
        os.replace(temp, DIRECTORY / "response")
        print("Decision submitted. Confirm on iPhone as well.")
        return
    raise SystemExit("No pending pairing request.")

if __name__ == "__main__":
    main()
