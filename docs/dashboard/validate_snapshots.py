#!/usr/bin/env python3
"""Check native Rust snapshot fixtures against v1 and the original host validator."""
import argparse
from datetime import timedelta
import importlib.util
import json
from pathlib import Path
from jsonschema import Draft202012Validator, FormatChecker

p = argparse.ArgumentParser(description=__doc__)
p.add_argument("directory", type=Path)
p.add_argument("--host-validator", type=Path, required=True)
a = p.parse_args()
spec = importlib.util.spec_from_file_location("catplay_host_status", a.host_validator)
host = importlib.util.module_from_spec(spec)
spec.loader.exec_module(host)
schema = Draft202012Validator(json.loads(Path(__file__).with_name("status-v1.schema.json").read_text()), format_checker=FormatChecker())
expected = {
    "unknown": ("unknown", "unknown", "unknown", "unknown", "unknown"),
    "connecting_car": ("available", "connecting", "disconnected", "unknown", "unknown"),
    "connecting_phone": ("available", "connected", "connecting", "active", "inactive"),
    "cluster_setup": ("available", "connected", "connected", "active", "negotiated"),
    "cluster_active_main_inactive": ("available", "connected", "connected", "inactive", "active"),
    "stale": ("available", "connected", "connected", "inactive", "active"),
    "phone_disconnected": ("available", "connected", "disconnected", "active", "inactive"),
    "car_disconnected": ("available", "disconnected", "disconnected", "unknown", "unknown"),
    "unavailable": ("unavailable", "unavailable", "unavailable", "unknown", "unknown"),
}
for name, states in expected.items():
    raw = (a.directory / (name + ".json")).read_bytes()
    snapshot = json.loads(raw)
    schema.validate(snapshot)
    observed = (snapshot["source"]["availability"], snapshot["links"]["car_usb"], snapshot["links"]["phone_session"], snapshot["displays"]["main"], snapshot["displays"]["alternate"])
    assert observed == states, (name, observed, states)
    assert snapshot["links"]["wifi"] == snapshot["links"]["bluetooth"] == "unknown"
    assert all(v is None for v in snapshot["acceptance"].values())
    assert len(raw) < 2048
    now = host.parse_utc(snapshot["captured_at"]) + timedelta(seconds=61 if name == "stale" else 0)
    result = host.check_payload(raw, now=now)
    assert result["ok"], (name, result)
    assert result["freshness"] == ("stale" if name == "stale" else "fresh")
    snapshot["password"] = "SENTINEL_SHOULD_NEVER_LEAK"
    denied = host.check_payload(json.dumps(snapshot).encode(), now=now)
    assert not denied["ok"] and "SENTINEL_SHOULD_NEVER_LEAK" not in json.dumps(denied)
    print(name + ": schema, host-validator and lifecycle PASS")
print(str(len(expected)) + " native runtime scenarios PASS; no hardware or service involved")
