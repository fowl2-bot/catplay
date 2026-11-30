#!/usr/bin/env python3
"""Local interactive consent for bounded kernel Bluetooth lab pairing."""
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from dataclasses import dataclass

DIRECTORY = Path("/run/catplay-lab-pairing-447")
SEQUENCE = r"[1-9][0-9]{0,19}"
PEER = r"(?:[0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}"


@dataclass(frozen=True)
class Request:
    mode: str
    sequence: str
    value: str

    @classmethod
    def parse(cls, request: str):
        # Retain compatibility with the existing numeric-comparison producer.
        match = re.fullmatch(rf"({SEQUENCE}) ([0-9]{{6}})", request)
        if match:
            return cls("numeric", *match.groups())
        match = re.fullmatch(rf"just-works ({SEQUENCE}) ({PEER})", request)
        if match:
            sequence, peer = match.groups()
            if peer.lower() != "00:00:00:00:00:00":
                return cls("just-works", sequence, peer)
        raise ValueError("Invalid pairing request.")

    def response(self, answer: str) -> str:
        if self.mode == "numeric" and answer == self.value:
            return f"accept {self.sequence} {self.value}\n"
        if self.mode == "just-works" and answer == "pair":
            return f"accept-just-works {self.sequence} {self.value}\n"
        return "reject\n"


def submit(directory: Path, original: str, response: str):
    # Recheck after human input. The Rust receiver separately validates the
    # exact current request identity, so an expiry during publication cannot
    # authorize a newer request.
    if (directory / "request").read_text().strip() != original:
        raise ValueError("Request changed or expired; no decision sent.")
    fd, name = tempfile.mkstemp(prefix="response.operator.", dir=directory)
    try:
        with os.fdopen(fd, "w") as out:
            out.write(response)
        if (directory / "request").read_text().strip() != original:
            raise ValueError("Request changed or expired; no decision sent.")
        os.replace(name, directory / "response")
    finally:
        Path(name).unlink(missing_ok=True)


def main():
    if os.geteuid() != 0 or not sys.stdin.isatty() or not sys.stdout.isatty():
        raise SystemExit("Run as root on an interactive local terminal.")
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        try:
            original = (DIRECTORY / "request").read_text().strip()
        except FileNotFoundError:
            time.sleep(0.2)
            continue
        try:
            request = Request.parse(original)
            if request.mode == "numeric":
                print(f"Compare with the iPhone: {request.value}")
                answer = input("Enter the six digits shown on your iPhone (or 'reject'): ").strip()
            else:
                print(f"Just Works pairing request from {request.value}.")
                print("No numeric comparison or MITM protection. Address is not proof of identity.")
                answer = input("Only if you just initiated this pairing, type 'pair' (otherwise reject): ").strip()
            submit(DIRECTORY, original, request.response(answer))
        except (ValueError, FileNotFoundError, EOFError):
            raise SystemExit("Invalid, changed or expired pairing request; no decision sent.")
        print("Decision submitted. Confirm on iPhone if prompted.")
        return
    raise SystemExit("No pending pairing request.")


if __name__ == "__main__":
    main()
