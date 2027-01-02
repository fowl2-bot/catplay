#!/usr/bin/env python3
"""Offline Chromium acceptance of the *actual Vite+ dist*, not source HTML.

Requires a development-host playwright Python package and Chromium. Routes
are fulfilled entirely from immutable bytes or synthetic local fixtures: no
listener, dongle, physical network, credential, or firmware write is involved.

Build first: pnpm run build
Run: python3 compiled-spa-smoke.py [--engine chromium|webkit] [--firmware-assets /path/to/web/assets]
Optional: --screenshots /tmp/catplay-e2e
"""

from __future__ import annotations

import argparse
import base64
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
import re
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parent
DIST = ROOT / "dist"
TEST_ORIGIN = "http://catplay.test"
VIEWPORTS = ((320, 694), (390, 844), (1280, 800))
SAMPLE_ALBUM_ART_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


def digest(content: bytes) -> str:
    return hashlib.sha256(content).hexdigest()


def read_assets(directory: Path) -> tuple[dict, dict[str, bytes]]:
    manifest = json.loads((directory / "asset-manifest.json").read_text())
    if manifest.get("version") != 1 or not isinstance(manifest.get("assets"), dict):
        raise AssertionError("unexpected build manifest")
    payloads = {}
    for name, entry in manifest["assets"].items():
        if not name.startswith("/") or ".." in name or not name.endswith((".html", ".js")):
            raise AssertionError(f"unexpected static route {name}")
        for kind, suffix in (("identity", ""), ("br", ".br"), ("gzip", ".gz")):
            payload = (directory / (name[1:] + suffix)).read_bytes()
            meta = entry[kind]
            assert len(payload) == meta["size"] and digest(payload) == meta["sha256"], (name, kind)
            payloads[name + suffix] = payload
    assert "/admin.html" in manifest["assets"]
    scripts = [name for name in manifest["assets"] if name.endswith(".js")]
    assert len(scripts) == 1
    assert scripts[0].lstrip("/") in payloads["/admin.html"].decode("utf8")
    expected = {"asset-manifest.json", *(name.lstrip("/") for name in payloads)}
    actual = {str(path.relative_to(directory)) for path in directory.rglob("*") if path.is_file()}
    assert actual == expected, f"unexpected or absent asset files: {actual ^ expected}"
    return manifest, payloads


def check_firmware_assets(directory: Path, manifest: dict, dist_files: dict[str, bytes]) -> None:
    pin, content = read_assets(directory)
    assert pin == manifest, "firmware embeds a different manifest; rebuild/re-pin all variants together"
    assert content == dist_files, "firmware has bytes different from local dist"
    print("PASS asset parity: six variant files, SHA-256 and manifest identical")


def sample_status(mode: str = "fresh") -> bytes:
    # Synthetic snapshots only. Never encode raw identifiers or unknown sensor
    # capabilities as affirmative values on behalf of a real vehicle.
    data = json.loads((ROOT / "sample-status-v1.json").read_text())
    when = datetime.now(timezone.utc)
    if mode == "stale":
        when -= timedelta(minutes=2)
    elif mode == "future":
        when += timedelta(minutes=2)
    elif mode == "aging":
        when -= timedelta(seconds=57)
    now = when.isoformat(timespec="seconds").replace("+00:00", "Z")
    data["captured_at"] = now
    data["source"]["last_transition_at"] = now
    if mode == "unknown":
        data["links"]["car_usb"] = "unknown"
        data["links"]["phone_session"] = "unknown"
        data["displays"]["main"] = "unknown"
        data["acceptance"]["recovery_verified"] = None
    elif mode == "extra_key":
        data["private_car_vin"] = "UNTRUSTED-NOT-FOR-UI"
    elif mode == "invalid_schema":
        data["schema_version"] = 999
    elif mode == "malformed":
        return b'{"secret":"UNTRUSTED-NOT-FOR-UI","incomplete":'
    return json.dumps(data, separators=(",", ":")).encode("utf8")


def test_browser(browser, files: dict[str, bytes], screenshot_dir: Path | None, engine: str) -> None:
    script_url = next(name for name in files if name.endswith('.js'))
    for width, height in VIEWPORTS:
        context = browser.new_context(viewport={"width": width, "height": height}, service_workers="block")
        page = context.new_page()
        seen = []
        errors = []
        status_mode = ["fresh"]
        settings_mode = ["locked"]
        diagnostics_mode = ["unavailable"]
        wifi_mode = ["unavailable"]
        firmware_mode = ["unavailable"]
        events_mode = ["unavailable"]
        deep_mode = ["unavailable"]
        pipeline_mode=['unavailable']
        now_playing_mode = ["unavailable"]
        bt_metrics_mode = ["unavailable"]
        unknown_protocol_mode = ["unavailable"]
        firmware_update_mode = ["unavailable"]
        firmware_update_posts = []
        firmware_upload_bytes = (bytes([0xD0, 0x0D, 0xFE, 0xED])
            + bytes(range(1, 61))
            + bytes([0xFF, 0x80, 0xFE, 0x7F, 0x00, 0xAA, 0x55, 0x01]) * 8)
        firmware_upload_sha = digest(firmware_upload_bytes)
        reboot_posts = []
        deep_reads = {'usb':0,'audio':0,'health':0}
        wifi_samples = [0]
        writes = []
        identity_posts = []
        identity_mode = ["fresh"]
        ssh_setting = {"name": "ssh_enabled", "type": "bool", "value": "true"}
        demo_properties = [
            {"name": "video_fps", "type": "int", "value": "30", "default": "30", "min": 1, "max": 60},
            {"name": "boot_enable", "type": "bool", "value": "true"},
            {"name": "public_name", "type": "string", "value": "CatPlay", "min_len": 1, "max_len": 32},
        ]

        allow_props = [
            {"name": "allow_phone_identifiers", "type": "bool", "value": "true"},
            {"name": "allow_log_export", "type": "bool", "value": "true"},
            {"name": "allow_quick_actions", "type": "bool", "value": "true"},
            {"name": "ssh_enabled", "type": "bool", "value": "true"},
            {"name": "video_fps", "type": "int", "value": "30", "min": 1, "max": 60},
        ]
        log_fetches = [0]

        def serve(route):
            request = route.request
            url = urlsplit(request.url)
            path = url.path
            seen.append((request.method, path, url.hostname))
            if url.scheme != "http" or url.hostname != "catplay.test":
                errors.append((request.method, request.url))
                route.fulfill(status=403, content_type="text/plain", body="blocked by test")
            elif request.method == "PUT" and path == "/prop/video_fps" and settings_mode[0] == "editable":
                writes.append(request.post_data)
                route.fulfill(status=200, content_type="text/plain", body=request.post_data or "")
            elif request.method == "PUT" and path == "/prop/ssh_enabled" and settings_mode[0] == "ssh":
                assert request.headers.get("content-type") == "text/plain; charset=utf-8"
                assert request.post_data in ("true", "false")
                ssh_setting["value"] = request.post_data
                route.fulfill(status=200, content_type="text/plain", body=ssh_setting["value"])
            elif request.method == "PUT" and path.startswith("/prop/allow_") and settings_mode[0] == "prefs":
                for item in allow_props:
                    if "/prop/" + item["name"] == path:
                        item["value"] = request.post_data
                route.fulfill(status=200, content_type="text/plain", body=request.post_data or "")
            elif request.method == "POST" and path == "/api/v1/phones/identifiers":
                identity_posts.append((request.headers.get("x-catplay-action"), request.post_data))
                if identity_mode[0] in ("fresh", "aging") and request.headers.get("x-catplay-action") == "1" \
                        and json.loads(request.post_data or "null") == {"confirm": True}:
                    age = timedelta(seconds=59.4) if identity_mode[0] == "aging" else timedelta(0)
                    stamp = (datetime.now(timezone.utc) - age).isoformat(timespec="milliseconds").replace("+00:00", "Z")
                    data = {"schema_version": 1, "sampled_at": stamp, "phones": [{
                        "slot": 1, "name": "<img src=x onerror=window.__pwned=1>Pixel", "model": "Pixel 9",
                        "bluetooth_mac": "AA:BB:CC:DD:EE:01", "wifi_mac": None, "device_id": "dev-ID_01"}]}
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(data))
                else:
                    route.fulfill(status=503, content_type="application/json", body='{"error":"unavailable"}')
            elif request.method == "POST" and path == "/api/v1/firmware/update":
                manifest_header = request.headers.get("x-catplay-firmware-manifest")
                firmware_update_posts.append((request.headers.get("x-catplay-action"),
                    request.headers.get("content-type"), manifest_header))
                assert request.headers.get("x-catplay-action") == "1"
                assert request.headers.get("content-type") == "application/octet-stream"
                manifest = json.loads(manifest_header or "null")
                assert isinstance(manifest, dict), manifest
                assert set(manifest) == {
                    "schema_version", "board", "version", "sha256", "allow_downgrade",
                }, f"unexpected manifest fields: {sorted(manifest)}"
                assert manifest["schema_version"] == 1
                assert manifest["board"] == "catplay,v851se-yunlian"
                assert manifest["version"] == "2026.12.31"
                assert manifest["sha256"] == firmware_upload_sha
                assert manifest["allow_downgrade"] is False
                route.fulfill(status=202, content_type="application/json",
                    body=json.dumps({"status":"pending_reboot","slot":"fit_b","boot_attempts":0}))
            elif request.method == "POST" and path == "/api/v1/firmware/reboot":
                reboot_posts.append((request.headers.get("x-catplay-action"), request.post_data))
                if firmware_update_mode[0] == "pending_reboot" and request.headers.get("x-catplay-action") == "1":
                    firmware_update_mode[0] = "rebooted"
                    route.fulfill(status=202, content_type="application/json", body='{"status":"reboot_requested"}')
                else:
                    route.fulfill(status=409, content_type="application/json", body='{"error":"no_pending_update"}')
            elif request.method != "GET":
                errors.append((request.method, request.url))
                route.fulfill(status=403, content_type="text/plain", body="blocked by test")
            elif path in ("/", "/admin.html"):
                route.fulfill(status=200, content_type="text/html; charset=utf-8", body=files["/admin.html"])
            elif path in files and path.endswith(".js"):
                route.fulfill(status=200, content_type="text/javascript; charset=utf-8", body=files[path])
            elif path == "/api/v1/status":
                if status_mode[0] == "unavailable":
                    route.fulfill(status=503, content_type="application/json", body=b'{"error":"unavailable"}')
                else:
                    route.fulfill(status=200, content_type="application/json", body=sample_status(status_mode[0]))
            elif path == "/api/v1/media/now-playing":
                if now_playing_mode[0] == "fresh":
                    data = {"available": True, "title": "Night Drive", "artist": "Band Name",
                            "album": "Album", "duration_ms": 180000, "elapsed_ms": 42000,
                            "playback_status": "playing", "source": "iap2"}
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(data))
                else:
                    route.fulfill(status=503, content_type="application/json", body='{"error":"unavailable"}')
            elif path == "/api/v1/media/album-art":
                if now_playing_mode[0] == "fresh":
                    route.fulfill(status=200, content_type="image/png", body=SAMPLE_ALBUM_ART_PNG)
                else:
                    route.fulfill(status=503, content_type="application/json", body='{"error":"unavailable"}')
            elif path == "/api/v1/diagnostics/audio/negotiation":
                route.fulfill(status=404, content_type="application/json", body='{"error":"not installed"}')
            elif path == "/api/v1/diagnostics/audio/pipeline":
                if pipeline_mode[0] == 'fresh':
                    stamp=datetime.now(timezone.utc).isoformat(timespec='milliseconds').replace('+00:00','Z')
                    d={"schema_version":1,"sampled_at":stamp,"sample_rate_hz":48000,"channels":2,
                       "source_queued_ms":61,"output_queued_ms":42,"source_capacity_ms":171,
                       "output_capacity_ms":42,"source_overflow_samples":0,
                       "output_overflow_samples":0,"transferred_timeline_samples":4096,"transfer_ready":True}
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(d))
                else:
                    route.fulfill(status=503,content_type='application/json',body='{"error":"source unavailable"}')
            elif path in (
                "/api/v1/diagnostics/usb", "/api/v1/diagnostics/audio",
                "/api/v1/diagnostics/health", "/api/v1/diagnostics/recovery",
            "/api/v1/diagnostics/audio/pipeline", "/api/v1/phones",
            ):
                if deep_mode[0] != 'fresh':
                    route.fulfill(status=404, content_type='application/json', body='{"error":"not installed"}')
                else:
                    stamp=datetime.now(timezone.utc).isoformat(timespec='milliseconds').replace('+00:00','Z')
                    d={"schema_version":1,"sampled_at":stamp}
                    if path.endswith('/usb'):
                        deep_reads['usb']+=1
                        d.update({"role":"device","enumeration":"configured","speed":"high",
                            "vbus_present":True,"advertised_ma":500,"resets":3+deep_reads['usb'],"disconnects":1,
                            "protocol_errors":0,"last_failure":"none"})
                    elif path.endswith('/audio'):
                        deep_reads['audio']+=1
                        d.update({"stream":"active","output_route":"headunit","input_route":"phone",
                            "sample_rate_hz":48000,"channels":2,"buffer_ms":40,"underruns":1+deep_reads['audio'],
                            "overruns":0,"ducking":"inactive"})
                    elif path.endswith('/health'):
                        d.update({"uptime_seconds":123,"soc_temp_mc":53000,"service_restarts":0,
                            "last_boot_reason":"power_on","watchdog":"unknown","brownouts":None})
                    elif path.endswith('/recovery'):
                        d.update({"boot_medium":"nand","active_slot":"a","fallback_slot":"b",
                            "image_integrity":"unknown","recovery_tested":"not_tested",
                            "fallback_available":None,"last_boot":"normal"})
                    else:
                        d.update({"session":"connected","slots":[
                            {"slot":1,"state":"connected","priority":1,"can_select":False},
                            {"slot":2,"state":"paired","priority":2,"can_select":False},
                        ]})
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(d))
            elif path == "/api/v1/events":
                if events_mode[0] == "fresh":
                    data = {"schema_version":1,"truncated":False,"events":[
                        {"seq":1,"uptime_ms":1000,"source":"usb","state":"connected","reason":"none"},
                        {"seq":2,"uptime_ms":2100,"source":"phone","state":"disconnected","reason":"timeout"},
                    ]}
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(data))
                else:
                    route.fulfill(status=404,content_type='application/json',body='{"error":"unavailable"}')
            elif path == "/api/v1/diagnostics/logs":
                route.fulfill(status=404, content_type="text/plain", body="not installed")
            elif path == "/api/v1/phones/control":
                route.fulfill(status=404, content_type="application/json", body='{"error":"not installed"}')
            elif path == "/api/v1/actions":
                route.fulfill(status=200, content_type="application/json", body='{"schema_version":1,"available":[]}')
            elif path == "/api/v1/diagnostics/wifi":
                if wifi_mode[0] == "fresh":
                    timestamp = datetime.now(timezone.utc).isoformat(timespec='milliseconds').replace('+00:00','Z')
                    wifi_samples[0] += 1
                    data = {"schema_version":1,"sampled_at":timestamp,"state":"connected","mode":"ap",
                        "channel":36,"frequency_mhz":5180,"signal_dbm":None,"client_count":1,
                        "tx_retries":0,"disconnects":None}
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(data))
                else:
                    route.fulfill(status=404,content_type='text/plain',body='unavailable')
            elif path == "/api/v1/firmware":
                if firmware_mode[0] == "fresh":
                    timestamp = datetime.now(timezone.utc).isoformat(timespec='seconds').replace('+00:00','Z')
                    data = {"schema_version":1,"sampled_at":timestamp,"firmware_version":"1.0",
                        "kernel_release":"5.4.0","rootfs_version":"2026-11-01","build_id":"dev-test",
                        "storage_total_bytes":1073741824,"storage_free_bytes":536870912,"update_state":"unknown"}
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(data))
                else:
                    route.fulfill(status=404,content_type='text/plain',body='unavailable')
            elif path == "/api/v1/firmware/update/status":
                if firmware_update_mode[0] in ("fresh", "pending_reboot", "active"):
                    state = "pending_reboot" if firmware_update_mode[0] == "pending_reboot" else (
                        "uploading" if firmware_update_mode[0] == "active" else "idle")
                    data = {"schema_version":1,"state":state,"ota_enabled":True,
                        "active_slot":"fit_a","target_slot":"fit_b",
                        "boot_attempts":0,"error":None}
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(data))
                elif firmware_update_mode[0] == "disabled":
                    route.fulfill(status=503,content_type='application/json',body='{"error":"ota_disabled"}')
                else:
                    route.fulfill(status=404,content_type='application/json',body='{"error":"not_installed"}')
            elif path == "/props":
                if settings_mode[0] == "editable":
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(demo_properties).encode("utf8"))
                elif settings_mode[0] == "ssh":
                    route.fulfill(status=200, content_type="application/json", body=json.dumps([ssh_setting]))
                elif settings_mode[0] == "prefs":
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(allow_props))
                else:
                    route.fulfill(status=403, content_type="application/json", body=b'{"secret_not_for_dom":"must not echo"}')
            elif path in ("/api/v1/diagnostics/bt-metrics", "/api/v1/diagnostics/unknown-protocol"):
                mode = bt_metrics_mode[0] if path.endswith("/bt-metrics") else unknown_protocol_mode[0]
                if mode == "fresh":
                    stamp = datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
                    if path.endswith("/bt-metrics"):
                        empty_latency = {"count": 0, "min_ms": None, "max_ms": None, "sum_ms": 0, "average_ms": None, "last_ms": None}
                        connect = {"count": 2, "min_ms": 80, "max_ms": 120, "sum_ms": 200, "average_ms": 100.0, "last_ms": 120}
                        def bt_backend(name, offset):
                            return {
                                "backend": name,
                                "connect_attempts": 2 + offset, "connect_successes": 2, "connect_failures": 0,
                                "reconnect_attempts": 0, "reconnect_successes": 0, "reconnect_failures": 0,
                                "pairing_attempts": 0, "pairing_successes": 0, "pairing_failures": 0,
                                "unexpected_drops": 0,
                                "connect_latency_ms": connect, "time_to_carplay_ms": empty_latency,
                                "pairing_latency_ms": empty_latency,
                            }
                        data = {"schema_version": 1, "sampled_at": stamp,
                                "backends": [bt_backend("bluez", 0), bt_backend("kernel", 1)]}
                    else:
                        data = {
                            "schema_version": 1, "sampled_at": stamp,
                            "entries": [{"channel": "iap2", "kind": "message_id", "key": "0x1234", "count": 3}],
                            "dropped_distinct": 2, "total_observations": 7,
                            "capture": {
                                "schema_version": 1, "enabled": True,
                                "entries": [{
                                    "channel": "iap2", "kind": "message_id", "key": "0x5678",
                                    "count": 1, "redacted": False, "byte_len": 4,
                                    "hex": "deadbeef", "truncated": False,
                                }],
                                "dropped_bytes": 0, "dropped_entries": 0, "truncated": False,
                            },
                        }
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(data))
                else:
                    route.fulfill(status=503, content_type="application/json", body='{"error":"unavailable"}')
            elif path in ("/api/v1/diagnostics/system", "/api/v1/diagnostics/headunit"):
                if diagnostics_mode[0] == "fresh":
                    stamp = datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")
                    if path.endswith("/system"):
                        data = {
                            "schema_version":1,"sampled_at":stamp,"mem_total_bytes":536870912,
                            "mem_available_bytes":268435456,"swap_total_bytes":0,"swap_free_bytes":0,
                            "process_rss_bytes":31457280,"process_rss_peak_bytes":33554432,
                            "uptime_seconds":180,"load_1":0.3,"load_5":0.5,"load_15":1.0,
                        }
                    else:
                        flags = {key: False for key in (
                            "alt_screen", "hevc", "view_areas", "corner_masks",
                            "vehicle_state_protocol", "session_management",
                        )}
                        data = {
                            "schema_version":1,"car_observed_at":stamp,"displays":[{
                                "width_px":800,"height_px":480,"max_fps":30,"input":{
                                    "knob":False,"low_fidelity_touch":False,"high_fidelity_touch":True,
                                    "touchpad":False,"primary_input_device":"touch_screen",
                                }}],"displays_truncated":False,"hid_devices_count":1,
                            "hid_devices_truncated":False,"car_enabled":flags,"phone_negotiated":None,
                        }
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(data).encode("utf8"))
                else:
                    route.fulfill(status=503, content_type="application/json", body=b'{"error":"unavailable"}')
            else:
                errors.append((request.method, request.url))
                route.fulfill(status=404, content_type="text/plain", body="unknown route")

        page.route("**/*", serve)
        page.goto(TEST_ORIGIN + "/", wait_until="domcontentloaded")
        page.wait_for_function("() => document.querySelector('#statusMessage')?.textContent.includes('Connected to status service')", timeout=7000)
        page.wait_for_function("() => document.querySelector('#settingsMessage')?.textContent.includes('Settings unavailable (403)')", timeout=7000)
        page.wait_for_function("() => document.querySelector('#systemDiagnosticsMessage')?.textContent.includes('System diagnostics unavailable (503)')", timeout=7000)
        page.wait_for_function("() => document.querySelector('#headunitDiagnosticsMessage')?.textContent.includes('unavailable')", timeout=7000)
        assert page.locator("#report").is_visible(), "compiled JS did not render live status"
        assert page.locator('#actions').count() == 1, "implemented quick actions panel must exist"
        assert all(page.locator('#action-' + name).is_disabled() for name in ['reconnect-phone','rescan-usb','restart-service','reboot-dongle'])
        # Phone identity is opt-in: the panel exists, nothing is requested or shown by default.
        assert page.locator('#phoneIdentityDisclosure').count() == 1
        assert page.locator('#showPhoneIdentifiersNow').count() == 1 and page.locator('#hidePhoneIdentifiers').count() == 1
        assert not identity_posts and page.locator('#phoneIdentifiersData').inner_text() == ''
        assert not page.locator('#phoneIdentifiersData').is_visible()
        # Experimental video bridge is mounted but collapsed and strictly click-to-start.
        assert page.locator('#videoBridge').count() == 1
        assert not page.locator('#videoBridge').evaluate("e => e.open"), "video bridge must start collapsed"
        assert page.locator('#videoMirrorStart').count() == 1 and page.locator('#videoMirrorStop').count() == 1
        assert page.locator('#videoMirrorCanvas').count() == 1
        assert page.locator('#videoSourceStart').count() == 1 and page.locator('#videoSourceStop').count() == 1
        assert page.locator('#videoSourceWidth').get_attribute('max') == '1280'
        assert page.locator('#videoSourceHeight').get_attribute('max') == '720'
        assert page.locator('#videoSourceFps').get_attribute('max') == '30'
        assert page.locator('#videoSourceBitrate').get_attribute('max') == '8000000'
        assert page.evaluate("() => document.getElementById('videoMirrorStatus').textContent.trim().length > 0")
        assert 'displayed' not in page.locator('#phoneIdentifiersMessage').inner_text()
        assert page.locator("#settings").locator("form").count() == 0, "locked settings exposed controls"
        assert page.locator("#settingsFilter").is_disabled(), "locked settings enabled filter"
        assert page.locator("#settingsLocked").is_visible(), "locked firmware must explain enrolment"
        assert not page.locator("#settingsEditor").is_visible(), "locked settings editor must be hidden"
        # Routes absent in the current firmware must not invent measurements.
        page.wait_for_function("() => document.querySelector('#wifiDetailsMessage')?.textContent.includes('unavailable')")
        page.wait_for_function("() => document.querySelector('#firmwareDetailsMessage')?.textContent.includes('unavailable')")
        page.wait_for_function("() => document.querySelector('#deviceEventsMessage')?.textContent.includes('unavailable')")
        assert page.locator('#deviceEventsList li').count() == 0
        for kind in ('usb','audio','health','recovery','phones'):
            page.wait_for_function("kind => document.getElementById(kind+'DeepMessage')?.textContent.includes('unavailable')", arg=kind)
            assert page.locator('#'+kind+'DeepData').locator('.metric, .phone-slot').count()==0
        assert 'Head-unit USB link: Connected' in page.locator('#usbDeepFallback').inner_text()
        assert 'Phone session: Connected' in page.locator('#phoneDeepFallback').inner_text()
        page.wait_for_function("() => document.querySelector('#audioPipelineMessage')?.textContent.includes('unavailable')")
        page.wait_for_function("() => document.querySelector('#nowPlayingMessage')?.textContent.includes('unavailable')")
        assert page.locator('#nowPlaying .now-playing-track').count()==0
        assert page.locator('#audioPipelineQueues .pcm-queue').count()==0
        assert page.locator('#wifiDetails .metric').count() == 0
        assert page.locator('#firmwareDetails .metric').count() == 0
        # Firmware update panel starts collapsed and calm when the status route is absent.
        page.wait_for_function("() => document.querySelector('#firmwareUpdateMessage')?.textContent.includes('not reported')")
        assert page.locator('#firmwareUpdateDetails').count() == 1
        assert not page.locator('#firmwareUpdateDetails').evaluate("e => e.open"), "firmware update must start collapsed"
        assert page.locator('#firmwareUpdateFile').get_attribute('accept') == '.itb,.fit,.bin,application/octet-stream'
        assert not page.locator('#firmwareUpdateAllowDowngrade').is_checked()
        assert page.locator('#firmwareUploadButton').is_disabled()
        assert page.locator('#firmwareRebootButton').is_disabled()
        assert page.locator('#firmwareUpdateStatus .metric').count() == 6
        assert 'Unknown' in page.locator('#firmwareUpdateStatus').inner_text()
        assert page.locator('#wifiLinkState').inner_text().lower() in ('unknown','connected','disconnected','connecting','unavailable')
        # Refresh All must include the newer optional panels yet never send
        # an action or edit settings without an explicit user confirmation.
        writes_before=len(writes)
        usb_gets_before=sum(path == '/api/v1/diagnostics/usb' for _,path,_ in seen)
        with page.expect_response(lambda response: urlsplit(response.url).path == '/api/v1/diagnostics/usb'):
            page.locator('#refreshAll').click()
        assert sum(path == '/api/v1/diagnostics/usb' for _,path,_ in seen) > usb_gets_before
        assert len(writes) == writes_before
        assert page.locator("#connectionTitle").inner_text() == "Display activity observed"
        assert page.locator("#stageDisplayValue").inner_text() == "Active observed"
        assert page.locator("#activityCount").inner_text() == "1 event"
        # The timeline holds only the observed session event so far.
        assert page.locator("#glitchList li").count() == 1
        page.locator("#glitchFilter").select_option("audio")
        assert page.locator("#glitchList li").count() == 0
        assert page.locator("#glitchEmpty").is_visible()
        page.locator("#glitchFilter").select_option("all")
        assert not page.locator("#technicalDetails").evaluate("e => e.open"), "advanced observations should be collapsed on mobile"
        assert "must not echo" not in page.locator("body").inner_text(), "untrusted backend error leaked"
        metrics = page.evaluate("""() => ({
            clientWidth: document.documentElement.clientWidth,
            scrollWidth: document.documentElement.scrollWidth,
            inputFont: parseFloat(getComputedStyle(document.querySelector('#settingsFilter')).fontSize),
            controls: [...document.querySelectorAll('button')].filter(e => e.getClientRects().length>0).map(e => e.getBoundingClientRect().height),
            nav: getComputedStyle(document.querySelector('.section-nav')).position,
        })""")
        assert metrics["scrollWidth"] <= metrics["clientWidth"], (width, metrics)
        assert metrics["inputFont"] >= 16 and all(x >= 44 for x in metrics["controls"]), (width, metrics)
        assert metrics["nav"] == "sticky"
        if screenshot_dir is not None:
            page.screenshot(path=str(screenshot_dir / f"compiled-spa-{engine}-{width}.png"), full_page=True)
        # Active section navigation updates after hash changes without network.
        page.locator('.section-nav a[href="#section-settings"]').click()
        page.wait_for_function("() => !!document.querySelector('a[href=\"#section-settings\"][aria-current=\"location\"]')", timeout=2000)
        page.locator('.section-nav a[href="#status"]').click()
        page.wait_for_function("() => !!document.querySelector('a[href=\"#status\"][aria-current=\"location\"]')", timeout=2000)
        events_mode[0] = 'fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/events'):
            page.locator('#reloadDeviceEvents').click()
        page.wait_for_function("() => document.querySelectorAll('#deviceEventsList li').length === 2")
        assert '+2.1s' in page.locator('#deviceEventsList li').first.inner_text()
        assert 'Timeout' in page.locator('#deviceEventsList li').first.inner_text()
        with page.expect_download(timeout=7000) as device_flight_download:
            page.locator('#exportDeviceEvents').click()
        device_csv=Path(device_flight_download.value.path()).read_text()
        assert 'Time,Type,Observation' in device_csv and 'Phone' not in device_csv.upper()[:5]
        assert 'Disconnected' in device_csv and 'Timeout' in device_csv
        events_mode[0] = 'unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/events'):
            page.locator('#reloadDeviceEvents').click()
        page.wait_for_function("() => document.querySelectorAll('#deviceEventsList li').length === 0")
        assert page.locator('#exportDeviceEvents').is_disabled()
        # The selected deeper views are all optional, and preserve truthful
        # empty/read-only states without inventing measurements or commands.
        deep_mode[0] = 'fresh'
        for kind, expected in [('usb','Configured'),('audio','48,000 Hz'),
                               ('health','Power On'),('recovery','Not Tested'),('phones','Phone slot 2')]:
            endpoint={'usb':'/api/v1/diagnostics/usb','audio':'/api/v1/diagnostics/audio',
                      'health':'/api/v1/diagnostics/health','recovery':'/api/v1/diagnostics/recovery',
                      'phones':'/api/v1/phones'}[kind]
            with page.expect_response(lambda r, endpoint=endpoint: urlsplit(r.url).path == endpoint):
                page.locator('#reload'+kind.capitalize()+'Deep').click()
            page.wait_for_function("k => !document.getElementById(k+'DeepMessage')?.textContent.includes('unavailable')",arg=kind)
            assert expected in page.locator('#'+kind+'DeepData').inner_text(),(kind, page.locator('#'+kind+'DeepData').inner_text())
            if kind == 'audio':
                audio_text = page.locator('#audioDeepData').inner_text()
                assert re.search(r'Underruns\s*\d', audio_text) and re.search(r'Overruns\s*0\b', audio_text), audio_text
            if kind == 'recovery':
                assert re.search(r'Fallback available\s*Unknown', page.locator('#recoveryDeepData').inner_text())
            if kind in ('usb','audio','health','recovery'):
                expected_nodes = {'usb':3,'audio':3,'health':3,'recovery':5}[kind]
                page.wait_for_function("([k,n]) => document.querySelectorAll('#'+k+'DeepVisual .evidence-node').length === n",arg=[kind,expected_nodes])
                assert page.locator('#'+kind+'DeepVisual').get_attribute('role')=='group'
        assert 'Configured' in page.locator('#usbDeepVisual').inner_text()
        assert 'Head unit' in page.locator('#audioDeepVisual').inner_text()
        # A second observed counter reading produces the only audio delta.
        page.locator('#glitchFilter').select_option('audio')
        assert page.locator('#glitchList li').count() == 0
        page.wait_for_timeout(12)
        page.locator('#reloadAudioDeep').click()
        page.wait_for_function("() => document.querySelectorAll('#glitchList li').length === 1")
        assert '1 more PCM underrun' in page.locator('#glitchList li').inner_text()
        page.locator('#glitchFilter').select_option('all')
        pipeline_mode[0]='fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/audio/pipeline'):
            page.locator('#reloadAudioPipeline').click()
        page.wait_for_function("() => document.querySelectorAll('#audioPipelineQueues .pcm-queue').length === 2")
        assert '61 / 171 ms' in page.locator('#audioPipelineQueues').inner_text()
        assert '42 / 42 ms' in page.locator('#audioPipelineQueues').inner_text()
        assert '4,096' in page.locator('#audioPipelineStats').inner_text()
        assert page.locator('#audioPipelineQueues [role="progressbar"]').count()==2
        assert page.locator('#audioPipelineQueues [role="progressbar"]').nth(1).get_attribute('aria-valuemax')=='42'
        assert 'not speaker latency' in page.locator('#audioPipelineMessage').inner_text()
        now_playing_mode[0]='fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/media/now-playing'):
            page.locator('#reloadNowPlaying').click()
        page.wait_for_function("() => document.querySelector('#nowPlaying .now-playing-title')?.textContent === 'Night Drive'")
        page.wait_for_function("""() => {
            const art = document.querySelector('#nowPlaying .now-playing-art');
            return art && !art.hidden && art.complete && art.naturalWidth > 0;
        }""")
        assert page.locator('#nowPlaying .now-playing-art').is_visible()
        assert page.locator('#nowPlaying .now-playing-art').evaluate("e => e.naturalWidth") == 1
        assert 'Band Name' in page.locator('#nowPlaying').inner_text()
        assert page.locator('#nowPlaying progress').evaluate("e => e.value > 23 && e.value < 24")
        assert '0:42 / 3:00' in page.locator('#nowPlaying .now-playing-time').inner_text()
        now_playing_mode[0]='unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/media/now-playing'):
            page.locator('#reloadNowPlaying').click()
        page.wait_for_function("() => document.querySelector('#nowPlayingMessage')?.textContent.includes('unavailable')")
        assert page.locator('#nowPlaying .now-playing-track').count()==0
        pipeline_mode[0]='unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/audio/pipeline'):
            page.locator('#reloadAudioPipeline').click()
        page.wait_for_function("() => document.querySelector('#audioPipelineMessage').textContent.startsWith('Stale (last seen')")
        assert page.locator('#audioPipelineQueues .pcm-queue').count()==2, 'last sample must stay, marked stale'
        assert page.locator('#audioPipelineStats .metric').count()>0
        assert 'unavailable' in page.locator('#audioPipelineMessage').inner_text()
        assert 'watchdog' in page.locator('#healthDeepVisual').inner_text().lower()
        assert 'Not Tested' in page.locator('#recoveryDeepVisual').inner_text()
        assert not page.locator('#recoveryDeepVisual button').count(), 'recovery path is always read only'
        assert 'USB Configured' in page.locator('#usbDeepSummary').inner_text()
        assert 'audio stream' in page.locator('#audioDeepSummary').inner_text()
        assert page.locator('#recovery').get_by_text('Read-only',exact=True).count()==1
        assert page.locator('#phonesDeepData .phone-slot').count()==2
        assert page.locator('#phonesDeepData .phone-slot button').count()==0, 'phone panel must be read-only'
        deep_mode[0]='unavailable'
        for kind in ('usb','audio','health','recovery','phones'):
            endpoint={'usb':'/api/v1/diagnostics/usb','audio':'/api/v1/diagnostics/audio',
                      'health':'/api/v1/diagnostics/health','recovery':'/api/v1/diagnostics/recovery',
                      'phones':'/api/v1/phones'}[kind]
            with page.expect_response(lambda r, endpoint=endpoint: urlsplit(r.url).path == endpoint):
                page.locator('#reload'+kind.capitalize()+'Deep').click()
            page.wait_for_function("k => document.getElementById(k+'DeepMessage')?.textContent.startsWith('Stale (last seen')",arg=kind)
            assert page.locator('#'+kind+'DeepData').locator('.metric, .phone-slot').count()>0, 'last observation must stay'
            if kind in ('usb','audio','health','recovery'):
                assert page.locator('#'+kind+'DeepSummary').inner_text().startswith('Stale: ')
                assert page.locator('#'+kind+'DeepVisual').get_attribute('data-stale')=='true'
        # Feature routes are strictly optional, and become useful when the
        # server explicitly advertises real measured data/commands.
        wifi_mode[0] = 'fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#reloadWifi').click()
        page.wait_for_function("() => document.querySelector('#wifiDetails')?.textContent.includes('5180 MHz')")
        assert 'signal' not in page.locator('#wifiDetails').inner_text().lower(), 'unsupported signal row must be absent'
        wifi_text = page.locator('#wifiDetails').inner_text()
        assert re.search(r'Station TX retries\s*0\b', wifi_text), wifi_text
        assert re.search(r'Station disconnects\s*Unknown', wifi_text), wifi_text
        # Manual refresh is NOT implicit history recording. Explicit capture
        # must start before sample history is populated; no background GETs.
        assert page.locator('#wifiClientsChart .graph-bar').count() == 0
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#wifiCaptureToggle').click()
        page.wait_for_function("() => document.querySelectorAll('#wifiClientsChart .graph-bar').length >= 1")
        page.wait_for_timeout(12)
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#reloadWifi').click()
        page.wait_for_function("() => document.querySelectorAll('#wifiClientsChart .graph-bar').length >= 2")
        assert page.locator('#wifiRetriesChart').count() == 0, 'unsupported TX retry history must be absent'
        page.locator('#wifiSampleDetails summary').click()
        assert page.locator('#wifiSampleRows tr').count()>=2
        assert 'Z' in page.locator('#wifiSampleRows tr').first.locator('td').first.inner_text()
        assert page.locator('#wifiSampleCount').inner_text().startswith('· 2')
        observed_bars=page.locator('#wifiClientsChart .graph-bar').count()
        page.locator('#wifiCaptureToggle').click()
        assert page.locator('#wifiCaptureToggle').inner_text().startswith('Start')
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#reloadWifi').click()
        assert page.locator('#wifiClientsChart .graph-bar').count() == observed_bars, 'manual refresh after capture stop must not log history'
        firmware_mode[0] = 'fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware'):
            page.locator('#reloadFirmware').click()
        page.wait_for_function("() => document.querySelector('#firmwareDetails')?.textContent.includes('5.4.0')")
        # Firmware update: explicit refresh, then reboot requires pending_reboot
        # and a second explicit click; 503 ota_disabled is stated calmly.
        page.locator('#firmwareUpdateDetails summary').click()
        assert page.locator('#firmwareUpdateDetails').evaluate("e => e.open")
        firmware_update_mode[0] = 'fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware/update/status'):
            page.locator('#firmwareStatusRefresh').click()
        page.wait_for_function("() => document.querySelector('#firmwareUpdateStatus')?.textContent.includes('fit_a')")
        assert 'idle' in page.locator('#firmwareUpdateStatus').inner_text()
        assert page.locator('#firmwareRebootButton').is_disabled()
        assert page.locator('#firmwareUploadButton').is_disabled()
        # Plain-HTTP offline context has no crypto.subtle: selection must
        # still hash via the bundled fallback and upload the exact manifest.
        page.locator('#firmwareUpdateFile').set_input_files({
            "name": "firmware.fit",
            "mimeType": "application/octet-stream",
            "buffer": firmware_upload_bytes,
        })
        page.wait_for_function(
            "sha => document.querySelector('#firmwareUpdateFileMessage')?.textContent.includes(sha)",
            arg=firmware_upload_sha,
        )
        page.locator('#firmwareUpdateVersion').fill('2026.12.31')
        assert not page.locator('#firmwareUploadButton').is_disabled()
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware/update'):
            page.locator('#firmwareUploadButton').click()
        page.wait_for_function("() => document.querySelector('#firmwareUpdateMessage')?.textContent.includes('Upload accepted (pending_reboot)')")
        assert len(firmware_update_posts) == 1, firmware_update_posts
        assert not page.locator('#firmwareRebootButton').is_disabled()
        assert not reboot_posts
        firmware_update_mode[0] = 'pending_reboot'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware/update/status'):
            page.locator('#firmwareStatusRefresh').click()
        page.wait_for_function("() => document.querySelector('#firmwareUpdateMessage')?.textContent.includes('pending_reboot')")
        assert not page.locator('#firmwareRebootButton').is_disabled()
        assert not reboot_posts
        page.locator('#firmwareRebootButton').click()
        assert not reboot_posts, 'first reboot click must only arm confirmation'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware/reboot'):
            page.locator('#firmwareRebootButton').click()
        assert reboot_posts == [('1', '{"confirm":true}')], reboot_posts
        assert page.locator('#firmwareRebootButton').is_disabled()
        page.wait_for_function("() => document.querySelector('#firmwareUpdateMessage')?.textContent.includes('Reboot request accepted')")
        firmware_update_mode[0] = 'disabled'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware/update/status'):
            page.locator('#firmwareStatusRefresh').click()
        page.wait_for_function("() => document.querySelector('#firmwareUpdateMessage')?.textContent.includes('ota_disabled')")
        assert page.locator('#firmwareUploadButton').is_disabled()
        assert page.locator('#firmwareRebootButton').is_disabled()
        assert len(firmware_update_posts) == 1
        wifi_mode[0] = 'unavailable'; firmware_mode[0] = 'unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#reloadWifi').click()
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware'):
            page.locator('#reloadFirmware').click()
        for panel in ('wifiDetails', 'firmwareDetails'):
            page.wait_for_function("id => document.getElementById(id+'Message').textContent.startsWith('Stale (last seen')", arg=panel)
            assert page.locator('#'+panel+' .metric').count()>0, 'last observation must stay'
        # Phone identity: explicit, confirmed, inert, hideable, expiring, never stored.
        assert not identity_posts
        page.locator('#phoneIdentityDisclosure summary').click()
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/phones/identifiers'):
            page.locator('#showPhoneIdentifiersNow').click()
        page.locator('#phoneIdentifiersData').wait_for(state='visible')
        assert identity_posts == [('1', '{"confirm":true}')], identity_posts
        identity_text = page.locator('#phoneIdentifiersData').inner_text()
        assert 'AA:BB:CC:DD:EE:01' in identity_text and 'Pixel 9' in identity_text and 'dev-ID_01' in identity_text
        assert '<img' in identity_text and page.locator('#phoneIdentifiersData img').count() == 0
        assert page.evaluate("() => window.__pwned") is None
        assert page.evaluate("() => localStorage.length + sessionStorage.length") == 0
        page.locator('#hidePhoneIdentifiers').click()
        assert page.locator('#phoneIdentifiersData').inner_text() == '' and not page.locator('#phoneIdentifiersData').is_visible()
        assert len(identity_posts) == 1, 'Hide must not send a request'
        identity_mode[0] = 'aging'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/phones/identifiers'):
            page.locator('#showPhoneIdentifiersNow').click()
        page.locator('#phoneIdentifiersData').wait_for(state='visible')
        page.wait_for_function("() => document.querySelector('#phoneIdentifiersMessage').textContent.includes('expired')", timeout=5000)
        assert page.locator('#phoneIdentifiersData').inner_text() == ''
        assert len(identity_posts) == 2, 'expiry must not re-request'
        identity_mode[0] = 'unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/phones/identifiers'):
            page.locator('#showPhoneIdentifiersNow').click()
        page.wait_for_function("() => document.querySelector('#phoneIdentifiersMessage').textContent.includes('unavailable')", timeout=5000)
        assert page.locator('#phoneIdentifiersData').inner_text() == '' and len(identity_posts) == 3
        # Export must work on plain HTTP without secure-context clipboard APIs.
        # The resulting local file contains only allowlisted, validated fields.
        status_mode[0] = 'fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/status'):
            page.locator('#reloadStatus').click()
        page.wait_for_function("() => document.querySelector('#statusMessage')?.textContent.includes('Connected to status service')", timeout=7000)
        with page.expect_download(timeout=7000) as info:
            page.locator("#downloadReport").click()
        downloaded = info.value
        export = json.loads(Path(downloaded.path()).read_text())
        assert export["report_version"] == 1 and export["status"]["engine"] == "available"
        assert export["system"] is None and export["headunit"] is None, "never observed, so nothing to keep"
        assert export["wifi"] is not None and export["freshness"]["wifi"]["stale"] is True
        assert export["freshness"]["wifi"]["source"] == "page_memory"
        assert export["audio_negotiation"] is None, "404 endpoint must be exported as null"
        assert all(key not in json.dumps(export) for key in ("board_id", "revisions", "secret_not_for_dom"))
        page.locator("#supportMessage").get_by_text("Diagnostics report downloaded", exact=False).wait_for()
        # Explicit settings demo. No write occurs on filtering or on a first
        # Reload click with unsaved edits. Only selecting Save issues one PUT.
        settings_mode[0] = "editable"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/props"):
            page.locator("#reloadSettings").click()
        page.locator("#settingsEditor").wait_for(state="visible")
        assert page.locator("#settings form.setting").count() == 3
        assert page.locator('label[for="prop-video_fps"] .setting-friendly').inner_text() == 'Video FPS'
        assert page.locator('label[for="prop-video_fps"] .setting-key').inner_text() == 'video_fps'
        if screenshot_dir is not None:
            page.locator("#section-settings").scroll_into_view_if_needed()
            page.screenshot(path=str(screenshot_dir / f"compiled-spa-{engine}-settings-{width}.png"), full_page=False)
        page.locator("#prop-video_fps").fill("47")
        assert "1 unsaved change" in page.locator("#settingsDirtyCount").inner_text()
        page.locator("#changedOnly").check()
        assert page.locator("#settings form.setting:visible").count() == 1
        before = sum(1 for method, path, _ in seen if method == "GET" and path == "/props")
        page.locator("#reloadSettings").click()
        assert "Reload settings again" in page.locator("#settingsMessage").inner_text()
        assert sum(1 for method, path, _ in seen if method == "GET" and path == "/props") == before
        assert page.locator("#prop-video_fps").input_value() == "47"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/props"):
            page.locator("#reloadSettings").click()
        assert page.locator("#prop-video_fps").input_value() == "30", "Reload did not discard edits after two clicks"
        page.locator("#changedOnly").uncheck()
        page.locator("#prop-video_fps").fill("48")
        assert not writes, "editing or filtering caused an automatic write"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/prop/video_fps"):
            page.locator("#prop-video_fps").locator("..").get_by_role("button", name="Save change").click()
        assert writes == ["48"], f"expected one explicit canonical write: {writes}"
        page.get_by_text("Saved", exact=True).wait_for()
        # After the #1139 export, Changes only must follow the saved non-default
        # (48 vs reported default 30); settings with no reported default never count.
        assert "1 saved value differs" in page.locator("#settingsDirtyCount").inner_text()
        page.locator("#changedOnly").check()
        assert page.locator("#settings form.setting:visible").count() == 1
        page.locator("#settingsFilter").fill("boot")
        assert page.locator("#settings form.setting:visible").count() == 0
        assert page.locator("#settingsEmpty").is_visible()
        page.locator("#settingsFilter").fill("")
        page.locator("#changedOnly").uncheck()
        assert not page.locator("#settingsEmpty").is_visible()
        settings_mode[0] = "ssh"
        page.locator("#reloadSettings").click()
        ssh = page.locator("#prop-ssh_enabled")
        ssh.wait_for(state="visible")
        assert page.locator("#settings form.setting").count() == 1
        assert ssh.input_value() == "true"
        ssh.select_option("false")
        with page.expect_response(lambda r: urlsplit(r.url).path == "/prop/ssh_enabled"):
            page.locator("#settings form").get_by_role("button", name="Save change").click()
        page.get_by_text("Saved", exact=True).wait_for()
        assert ssh.input_value() == "false"
        # Firmware-supplied settings are named, grouped and explain scope/timing;
        # allow_* preferences limit local features and are not authentication.
        settings_mode[0] = "prefs"
        page.locator("#reloadSettings").click()
        page.locator("#prop-allow_log_export").wait_for(state="visible")
        settings_text = page.locator("#settings").inner_text()
        assert "Allow device log access" in settings_text and "not admin authentication" in settings_text
        assert "Default not reported by this firmware" in settings_text, "client must not invent defaults"
        assert page.locator("#settings .group-head").count() >= 2
        assert page.locator("#prop-video_fps").is_visible(), "unknown keys still render"
        # Turning log access off keeps the report usable and omits only the logs.
        page.locator("#prop-allow_log_export").select_option("false")
        with page.expect_response(lambda r: urlsplit(r.url).path == "/prop/allow_log_export"):
            page.locator("#prop-allow_log_export").locator("..").get_by_role("button", name="Save change").click()
        page.get_by_text("Saved", exact=True).first.wait_for()
        page.wait_for_function("() => document.querySelector('#supportMessage').textContent.includes('without device logs')", timeout=3000)
        assert not page.locator("#downloadReport").is_disabled(), "report must stay usable without logs"
        # Quick actions off: the buttons are disabled with an explanation.
        page.locator("#prop-allow_quick_actions").select_option("false")
        with page.expect_response(lambda r: urlsplit(r.url).path == "/prop/allow_quick_actions"):
            page.locator("#prop-allow_quick_actions").locator("..").get_by_role("button", name="Save change").click()
        page.wait_for_function("() => document.querySelector('#actionsMessage').textContent.includes('allow_quick_actions')", timeout=3000)
        assert page.locator("#action-restart-service").is_disabled()
        # Phone identifiers off: nothing visible and the control is unavailable.
        page.locator("#prop-allow_phone_identifiers").select_option("false")
        with page.expect_response(lambda r: urlsplit(r.url).path == "/prop/allow_phone_identifiers"):
            page.locator("#prop-allow_phone_identifiers").locator("..").get_by_role("button", name="Save change").click()
        page.wait_for_function("() => document.querySelector('#showPhoneIdentifiersNow').disabled", timeout=3000)
        assert page.locator("#phoneIdentifiersData").evaluate("e => e.children.length") == 0
        # Dashboard preferences: panel hiding with restore, pause and cadence.
        page.locator("#dashboardPrefsBox summary").click()
        page.locator("#pref-panel-usb").uncheck()
        assert not page.locator("#usb").is_visible()
        assert page.locator('.section-nav a[href="#usb"]').is_hidden()
        assert page.locator("#status").is_visible() and page.locator("#section-settings").is_visible()
        page.locator("#pref-paused").check()
        assert "paused" in page.locator("#refreshState").inner_text().lower()
        page.reload()
        page.locator("#dashboardPrefsBox summary").click()
        assert not page.locator("#usb").is_visible(), "panel choice must persist"
        assert page.locator("#pref-paused").is_checked(), "pause must persist"
        page.locator("#pref-restore").click()
        assert page.locator("#usb").is_visible()
        assert not page.locator("#pref-paused").is_checked()
        assert "dashboard defaults restored" in page.locator("#dashboardPrefsMessage").inner_text().lower()
        assert not any("catplay.dashboard.prefs" in str(v) and ("mac" in str(v).lower()) for v in [page.evaluate("() => localStorage.getItem('catplay.dashboard.prefs.v1')")])
        settings_mode[0] = "locked"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/props"):
            page.locator("#reloadSettings").click()
        page.locator("#settingsLocked").wait_for(state="visible")
        assert page.locator("#settings form.setting:visible").count() == 0
        assert not page.locator("#settingsEditor").is_visible()
        # Both optional diagnostics work when present, and keep the last values
        # marked stale if a subsequent request is unavailable.
        diagnostics_mode[0] = "fresh"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/system"):
            page.locator("#reloadSystemDiagnostics").click()
        page.locator("#systemDiagnostics progress").wait_for(state="visible")
        assert page.locator("#systemDiagnostics progress").evaluate("e => e.value") == 50
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/headunit"):
            page.locator("#reloadHeadunitDiagnostics").click()
        assert "Touch Screen" in page.locator("#headunitDiagnostics").inner_text()
        assert page.locator('#headunitDiagnostics .display-preview').count() == 1
        assert 'Precision touch' in page.locator('#headunitDiagnostics').inner_text()
        if screenshot_dir is not None:
            page.locator("#system").scroll_into_view_if_needed()
            page.screenshot(path=str(screenshot_dir / f"compiled-spa-{engine}-diagnostics-{width}.png"), full_page=False)
        diagnostics_mode[0] = "unavailable"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/system"):
            page.locator("#reloadSystemDiagnostics").click()
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/headunit"):
            page.locator("#reloadHeadunitDiagnostics").click()
        for panel in ('systemDiagnostics', 'headunitDiagnostics'):
            page.wait_for_function("id => document.getElementById(id+'Message').textContent.startsWith('Stale (last seen')", arg=panel)
            assert page.locator('#'+panel).get_attribute('data-stale')=='true'
            assert page.locator('#'+panel).evaluate("e => e.children.length") > 0
        # Bluetooth metrics and unknown-protocol diagnostics: absent routes
        # stay cleared, fresh payloads render their bounded tables (capture
        # collapsed), and a 503 clears them back to the calm unavailable state.
        assert page.locator('#btMetrics table').count() == 0
        assert page.locator('#unknownProtocol table').count() == 0
        bt_metrics_mode[0] = "fresh"
        unknown_protocol_mode[0] = "fresh"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/bt-metrics"):
            page.locator("#reloadBtMetrics").click()
        page.wait_for_function("() => document.querySelector('#btMetricsMessage')?.textContent.includes('live')")
        assert page.locator('#btMetrics table').count() == 1
        assert page.locator('#btMetrics thead th').all_inner_texts() == ['Metric', 'bluez', 'kernel']
        assert page.locator('#btMetrics tbody tr').first.locator('td').all_inner_texts() == ['Connect attempts', '2', '3']
        assert 'Time to CarPlay latency' in page.locator('#btMetrics').inner_text()
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/unknown-protocol"):
            page.locator("#reloadUnknownProtocol").click()
        page.wait_for_function("() => document.querySelector('#unknownProtocolMessage')?.textContent.includes('live')")
        unknown_text = page.locator('#unknownProtocol').text_content()
        assert 'dropped_distinct: 2' in unknown_text and 'total_observations: 7' in unknown_text
        unknown_rows = page.locator('#unknownProtocol > table tbody tr').all_inner_texts()
        assert len(unknown_rows) == 1 and all(part in unknown_rows[0] for part in ('iap2', 'message_id', '0x1234', '3')), unknown_rows
        capture_details = page.locator('#unknownProtocol details')
        assert capture_details.count() == 1
        assert not capture_details.evaluate("e => e.open"), "capture details must start collapsed"
        capture_text = capture_details.text_content()
        assert 'Opt-in raw capture' in capture_text and 'deadbeef' in capture_text and 'truncated: false' in capture_text
        bt_metrics_mode[0] = "unavailable"
        unknown_protocol_mode[0] = "unavailable"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/bt-metrics") as bt_reply:
            page.locator("#reloadBtMetrics").click()
        assert bt_reply.value.status == 503
        with page.expect_response(lambda r: urlsplit(r.url).path == "/api/v1/diagnostics/unknown-protocol") as unknown_reply:
            page.locator("#reloadUnknownProtocol").click()
        assert unknown_reply.value.status == 503
        page.wait_for_function("() => document.querySelector('#btMetricsMessage')?.textContent === 'Bluetooth metrics unavailable.'")
        page.wait_for_function("() => document.querySelector('#unknownProtocolMessage')?.textContent === 'Unknown-protocol diagnostics unavailable.'")
        assert page.locator('#btMetrics table').count() == 0
        assert page.locator('#unknownProtocol details, #unknownProtocol table').count() == 0
        def refresh_status(mode: str, healthy: bool):
            status_mode[0] = mode
            # Reset the status label so successive negative cases cannot pass
            # solely because the preceding case already showed Stale.
            page.locator("#statusMessage").evaluate("e => e.textContent = 'Pending test response'")
            with page.expect_response(
                lambda response: urlsplit(response.url).path == "/api/v1/status",
                timeout=7000,
            ) as reply:
                page.locator("#reloadStatus").click()
            assert reply.value.status == (200 if mode != "unavailable" else 503)
            expected = "Connected to status service" if healthy else "Stale (last seen"
            page.wait_for_function(
                "expected => document.querySelector('#statusMessage')?.textContent.includes(expected)",
                arg=expected,
                timeout=7000,
            )
            # The last report stays on screen; only its label changes.
            assert page.locator("#report").is_visible(), (mode, healthy)
            assert (page.locator("#report").get_attribute("data-stale") is None) == healthy, (mode, healthy)

        refresh_status("unavailable", False)
        refresh_status("fresh", True)
        # Pause auto refresh, load a report that is 57 s old, and require the
        # expiry timer (not a poll) to mark it and the guide's dependent state.
        page.locator("#pref-paused").check()
        refresh_status("aging", True)
        status_hits = [0]
        page.on("request", lambda r: status_hits.__setitem__(0, status_hits[0] + (urlsplit(r.url).path == "/api/v1/status")))
        page.wait_for_function("() => document.querySelector('#statusBadge')?.textContent === 'Status stale'", timeout=9000)
        assert page.locator("#report").is_visible()
        assert page.locator("#report").get_attribute("data-stale") == "true"
        assert status_hits[0] == 0, "expiry must not need a poll while paused"
        assert page.locator("#pref-paused").is_checked()
        page.locator("#pref-paused").uncheck()
        refresh_status("fresh", True)
        # Unknown capabilities must not be guessed or presented as connected.
        refresh_status("unknown", True)
        assert page.locator("#stageUsbValue").inner_text() == "Unknown"
        assert page.locator("#stagePhoneValue").inner_text() == "Unknown"
        page.locator("#technicalDetails summary").click()
        car_usb = page.locator("#panels .metric").filter(has_text="Car USB session").locator(".value")
        car_usb.get_by_text("Unknown", exact=True).wait_for(timeout=7000)
        assert car_usb.inner_text() == "Unknown", "unobserved USB incorrectly inferred as connected"
        # Even HTTP 200 is not proof of live state: reject old clocks, future
        # clocks, invalid schema and attacker-controlled unexpected fields.
        for mode in ("stale", "future", "invalid_schema", "extra_key", "malformed"):
            refresh_status(mode, False)
            assert "UNTRUSTED-NOT-FOR-UI" not in page.locator("body").inner_text(), f"{mode} leaked raw input"
        refresh_status("fresh", True)
        page.locator("#activityDetails summary").click()
        activity = page.locator("#activityList li")
        assert 2 <= activity.count() <= 128, "session activity must remain bounded"
        assert "Status feed restored" in activity.first.inner_text(), f"recovery must be visible in the activity timeline: {activity.all_inner_texts()}"
        page.locator('#activityFilter').select_option('feed')
        assert page.locator('#activityList li').count() <= activity.count()
        with page.expect_download(timeout=7000) as flight_download:
            page.locator('#activityExport').click()
        csv = Path(flight_download.value.path()).read_text()
        assert 'Time,Type,Observation' in csv and 'Status feed restored' in csv
        assert 'USB:' not in csv, 'filtered CSV must contain only feed events'
        page.locator('#activityClear').click()
        assert page.locator('#activityList li').count() == 0
        assert page.locator('#activityExport').is_disabled()
        assert not errors, f"unexpected network routes or methods: {errors}"
        # Identity stays opt-in and never leaks into exports; no storage is used.
        assert page.locator('#phoneIdentityDisclosure').count() == 1
        assert len(identity_posts) == 3, identity_posts
        assert 'dev-ID_01' not in csv and 'AA:BB:CC' not in csv and 'Pixel' not in csv
        assert 'AA:BB:CC' not in json.dumps(export) and 'dev-ID_01' not in json.dumps(export)
        assert page.locator('#actions').count() == 1
        assert not errors, f"unexpected network routes or methods: {errors}"
        assert {path for _, path, _ in seen} == {
            "/", script_url, "/props", "/api/v1/status", "/prop/video_fps", "/prop/ssh_enabled",
            "/prop/allow_log_export", "/prop/allow_quick_actions", "/prop/allow_phone_identifiers",
            "/api/v1/diagnostics/system", "/api/v1/diagnostics/headunit",
            "/api/v1/diagnostics/bt-metrics", "/api/v1/diagnostics/unknown-protocol",
            "/api/v1/diagnostics/wifi", "/api/v1/firmware", "/api/v1/actions",
            "/api/v1/firmware/update/status", "/api/v1/firmware/update", "/api/v1/firmware/reboot",
            "/api/v1/events",
            "/api/v1/diagnostics/usb", "/api/v1/diagnostics/audio",
            "/api/v1/diagnostics/health", "/api/v1/diagnostics/recovery",
            "/api/v1/diagnostics/audio/pipeline", "/api/v1/diagnostics/audio/negotiation",
            "/api/v1/media/now-playing", "/api/v1/media/album-art",
            "/api/v1/phones", "/api/v1/phones/identifiers", "/api/v1/phones/control",
            "/api/v1/diagnostics/logs",
        }, seen
        assert sum(method == "PUT" for method, _, _ in seen) == 5, seen
        assert sum(method == 'POST' for method,_,_ in seen) == len(identity_posts) + len(firmware_update_posts) + len(reboot_posts) == 5, seen
        assert all(path in ('/api/v1/phones/identifiers', '/api/v1/firmware/update', '/api/v1/firmware/reboot')
            for method, path, _ in seen if method == 'POST'), seen
        assert len(firmware_update_posts) == 1, firmware_update_posts
        print(f"PASS {engine} SPA {width}x{height}: redacted download, explicit one-PUT settings, 403 lock, stale-marked status/recovery, no overflow/unknown URLs")
        context.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--firmware-assets", type=Path, help="Read-only firmware asset directory to verify exact pin")
    parser.add_argument("--screenshots", type=Path, help="Save simulated browser screenshots here")
    parser.add_argument("--engine", choices=("chromium", "webkit"), default="chromium", help="Playwright browser engine")
    parser.add_argument("--check-assets-only", action="store_true", help="Run SHA+firmware checks without Playwright")
    options = parser.parse_args()
    manifest, files = read_assets(DIST)
    if options.firmware_assets:
        check_firmware_assets(options.firmware_assets, manifest, files)
    if options.check_assets_only:
        return
    if options.screenshots:
        options.screenshots.mkdir(parents=True, exist_ok=True)
    from playwright.sync_api import sync_playwright  # optional dev dependency
    with sync_playwright() as p:
        launcher = getattr(p, options.engine)
        binary = os.environ.get("CHROMIUM_BIN" if options.engine == "chromium" else "WEBKIT_BIN")
        browser = launcher.launch(headless=True, executable_path=binary or None)
        try:
            test_browser(browser, files, options.screenshots, options.engine)
        finally:
            browser.close()


if __name__ == "__main__":
    main()
