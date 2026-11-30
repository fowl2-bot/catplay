#!/usr/bin/env python3
"""Diagnostic variant of the bounded authenticated USB MFi bench transport."""
import pathlib, sys
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from usb_mfi_transport import main

# Diagnostic mode enables stale cleanup helpers before run; same lifecycle core.
if __name__ == "__main__":
    raise SystemExit(main(["--cleanup-stale-local", "--cleanup-stale-remote"] + sys.argv[1:]))
