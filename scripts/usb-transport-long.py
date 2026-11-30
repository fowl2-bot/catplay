#!/usr/bin/env python3
"""Bounded authenticated USB MFi bench transport with lifecycle cleanup."""
import pathlib, sys
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from usb_mfi_transport import main

if __name__ == "__main__":
    raise SystemExit(main())
