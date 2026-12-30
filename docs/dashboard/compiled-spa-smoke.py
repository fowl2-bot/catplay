#!/usr/bin/env python3
"""Offline Chromium acceptance of the *actual Vite+ dist*, not source HTML.

Requires a development-host playwright Python package and Chromium. Routes
are fulfilled entirely from immutable bytes or synthetic local fixtures: no
listener, dongle, physical network, credential, or firmware write is involved.

Build first: npm run build
Run: python3 compiled-spa-smoke.py [--engine chromium|webkit] [--firmware-assets /path/to/web/assets]
Optional: --screenshots /tmp/catplay-e2e
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parent
DIST = ROOT / "dist"
TEST_ORIGIN = "http://catplay.test"
VIEWPORTS = ((320, 694), (390, 844), (1280, 800))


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
        actions_mode = ["unavailable"]
        events_mode = ["unavailable"]
        deep_mode = ["unavailable"]
        deep_writes = []
        identifier_mode = ['unavailable']
        identifier_requests = []
        pipeline_mode=['unavailable']
        deep_reads = {'usb':0,'audio':0,'health':0}
        wifi_samples = [0]
        action_writes = []
        writes = []
        ssh_setting = {"name": "ssh_enabled", "type": "bool", "value": "true"}
        demo_properties = [
            {"name": "video_fps", "type": "int", "value": "30", "min": 1, "max": 60},
            {"name": "boot_enable", "type": "bool", "value": "true"},
            {"name": "public_name", "type": "string", "value": "CatPlay", "min_len": 1, "max_len": 32},
        ]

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
            elif request.method == "POST" and path == "/api/v1/actions/reconnect-phone" and actions_mode[0] == "advertised":
                assert request.headers.get('content-type') == 'application/json'
                assert request.headers.get('x-catplay-action') == '1'
                assert request.post_data == '{"confirm":true}'
                action_writes.append(path)
                route.fulfill(status=202, content_type='application/json', body='{"accepted":true}')
            elif request.method == "POST" and path == "/api/v1/phones/identifiers":
                assert request.headers.get('content-type') == 'application/json'
                assert request.headers.get('x-catplay-action') == '1'
                assert request.post_data == '{"confirm":true}'
                identifier_requests.append(path)
                if identifier_mode[0] == 'fresh':
                    sample = {
                        'schema_version':1,
                        'sampled_at':datetime.now(timezone.utc).isoformat(timespec='seconds').replace('+00:00','Z'),
                        'phones':[{'slot':2,'name':'Sample <img src=x onerror=alert(1)>',
                            'model':'Synthetic Test Phone','bluetooth_mac':'00:11:22:AA:bb:CC',
                            'wifi_mac':None,'device_id':'synthetic-local.2'}],
                    }
                    route.fulfill(status=200,content_type='application/json',body=json.dumps(sample))
                else:
                    route.fulfill(status=503,content_type='application/json',body='{ "secret_failure":"never echo" }')
            elif request.method == "POST" and path == "/api/v1/phones/select" and deep_mode[0] == "fresh":
                assert request.headers.get('content-type') == 'application/json'
                assert request.headers.get('x-catplay-action') == '1'
                assert json.loads(request.post_data) == {"slot":2,"confirm":True}
                deep_writes.append(path)
                route.fulfill(status=202,content_type='application/json',body='{"accepted":true}')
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
                            {"slot":2,"state":"paired","priority":2,"can_select":True},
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
            elif path == "/api/v1/actions":
                if actions_mode[0] == "advertised":
                    route.fulfill(status=200, content_type='application/json', body='{"schema_version":1,"available":["reconnect-phone"]}')
                else:
                    route.fulfill(status=404, content_type='application/json', body='{"error":"unavailable"}')
            elif path == "/api/v1/diagnostics/wifi":
                if wifi_mode[0] == "fresh":
                    timestamp = datetime.now(timezone.utc).isoformat(timespec='milliseconds').replace('+00:00','Z')
                    wifi_samples[0] += 1
                    data = {"schema_version":1,"sampled_at":timestamp,"state":"connected","mode":"ap",
                        "channel":36,"frequency_mhz":5180,"signal_dbm":None,"client_count":1,
                        "tx_retries":10 + wifi_samples[0] * 3,"disconnects":0}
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
            elif path == "/props":
                if settings_mode[0] == "editable":
                    route.fulfill(status=200, content_type="application/json", body=json.dumps(demo_properties).encode("utf8"))
                elif settings_mode[0] == "ssh":
                    route.fulfill(status=200, content_type="application/json", body=json.dumps([ssh_setting]))
                else:
                    route.fulfill(status=403, content_type="application/json", body=b'{"secret_not_for_dom":"must not echo"}')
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
        assert identifier_requests == [], 'default page and status must never request phone identities'
        assert page.locator('#phoneIdentifiersData').is_hidden()
        assert page.evaluate("localStorage.getItem('catplay.phone_identifiers.show_every_time.v1')") is None
        assert page.locator("#settings").locator("form").count() == 0, "locked settings exposed controls"
        assert page.locator("#settingsFilter").is_disabled(), "locked settings enabled filter"
        assert page.locator("#settingsLocked").is_visible(), "locked firmware must explain enrolment"
        assert not page.locator("#settingsEditor").is_visible(), "locked settings editor must be hidden"
        # Routes absent in the current firmware must not invent signal data,
        # build details or turn on potentially disruptive actions.
        assert all(page.locator('#action-' + name).is_disabled() for name in
            ['reconnect-phone','rescan-usb','restart-service','reboot-dongle'])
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
        assert page.locator('#audioPipelineQueues .pcm-queue').count()==0
        assert page.locator('#wifiDetails .metric').count() == 0
        assert page.locator('#firmwareDetails .metric').count() == 0
        assert page.locator('#wifiLinkState').inner_text().lower() in ('unknown','connected','disconnected','connecting','unavailable')
        # Refresh All must include the newer optional panels yet never send
        # an action or edit settings without an explicit user confirmation.
        writes_before=(len(writes),len(action_writes),len(deep_writes))
        usb_gets_before=sum(path == '/api/v1/diagnostics/usb' for _,path,_ in seen)
        with page.expect_response(lambda response: urlsplit(response.url).path == '/api/v1/diagnostics/usb'):
            page.locator('#refreshAll').click()
        assert sum(path == '/api/v1/diagnostics/usb' for _,path,_ in seen) > usb_gets_before
        assert (len(writes),len(action_writes),len(deep_writes)) == writes_before
        assert page.locator("#connectionTitle").inner_text() == "Display activity observed"
        assert page.locator("#stageDisplayValue").inner_text() == "Active observed"
        assert page.locator("#activityCount").inner_text() == "1 event"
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
                               ('health','53.0 °C'),('recovery','Not Tested'),('phones','Phone slot 2')]:
            endpoint={'usb':'/api/v1/diagnostics/usb','audio':'/api/v1/diagnostics/audio',
                      'health':'/api/v1/diagnostics/health','recovery':'/api/v1/diagnostics/recovery',
                      'phones':'/api/v1/phones'}[kind]
            with page.expect_response(lambda r, endpoint=endpoint: urlsplit(r.url).path == endpoint):
                page.locator('#reload'+kind.capitalize()+'Deep').click()
            page.wait_for_function("k => !document.getElementById(k+'DeepMessage')?.textContent.includes('unavailable')",arg=kind)
            assert expected in page.locator('#'+kind+'DeepData').inner_text(),(kind, page.locator('#'+kind+'DeepData').inner_text())
            if kind in ('usb','audio','health','recovery'):
                page.wait_for_function("k => document.querySelectorAll('#'+k+'DeepVisual .evidence-node').length === 4",arg=kind)
                assert page.locator('#'+kind+'DeepVisual').get_attribute('role')=='group'
        assert 'Configured' in page.locator('#usbDeepVisual').inner_text()
        assert 'Head unit' in page.locator('#audioDeepVisual').inner_text()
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
        pipeline_mode[0]='unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/audio/pipeline'):
            page.locator('#reloadAudioPipeline').click()
        page.wait_for_function("() => document.querySelectorAll('#audioPipelineQueues .pcm-queue').length === 0")
        assert page.locator('#audioPipelineStats .metric').count()==0
        assert 'unavailable' in page.locator('#audioPipelineMessage').inner_text()
        assert '53.0 °C' in page.locator('#healthDeepVisual').inner_text()
        assert 'Not Tested' in page.locator('#recoveryDeepVisual').inner_text()
        assert not page.locator('#recoveryDeepVisual button').count(), 'recovery path is always read only'
        # Two coherent USB and audio source samples render honest cumulative
        # differences (not inferred rates). Missing source later clears them.
        page.wait_for_timeout(12)
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/usb'):
            page.locator('#reloadUsbDeep').click()
        page.wait_for_function("() => document.querySelector('#usbDeepSummary')?.textContent.includes('+1 usb resets since previous sample')")
        page.wait_for_timeout(12)
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/audio'):
            page.locator('#reloadAudioDeep').click()
        page.wait_for_function("() => document.querySelector('#audioDeepSummary')?.textContent.includes('+1 audio underruns since previous sample')")
        assert page.locator('#recovery').get_by_text('Read-only',exact=True).count()==1
        assert page.locator('#phonesDeepData .phone-slot').count()==2
        assert page.locator('#phonesDeepData .phone-slot').first.locator('button').is_disabled()
        phone_button=page.locator('#phonesDeepData .phone-slot').nth(1).locator('button')
        assert phone_button.is_enabled()
        phone_button.click()
        assert phone_button.inner_text()=='Confirm switch' and not deep_writes
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/phones/select'):
            phone_button.click()
        assert deep_writes == ['/api/v1/phones/select']
        assert page.locator('#phonesDeepData .phone-slot').nth(1).locator('button').is_disabled()
        deep_mode[0]='unavailable'
        for kind in ('usb','audio','health','recovery','phones'):
            endpoint={'usb':'/api/v1/diagnostics/usb','audio':'/api/v1/diagnostics/audio',
                      'health':'/api/v1/diagnostics/health','recovery':'/api/v1/diagnostics/recovery',
                      'phones':'/api/v1/phones'}[kind]
            with page.expect_response(lambda r, endpoint=endpoint: urlsplit(r.url).path == endpoint):
                page.locator('#reload'+kind.capitalize()+'Deep').click()
            page.wait_for_function("k => document.getElementById(k+'DeepData')?.children.length === 0",arg=kind)
            if kind in ('usb','audio','health','recovery'):
                assert 'No fresh measurements' in page.locator('#'+kind+'DeepSummary').inner_text()
                assert page.locator('#'+kind+'DeepVisual .evidence-node').count()==0, 'stale visual evidence must be erased'
        # Feature routes are strictly optional, and become useful when the
        # server explicitly advertises real measured data/commands.
        wifi_mode[0] = 'fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#reloadWifi').click()
        page.wait_for_function("() => document.querySelector('#wifiDetails')?.textContent.includes('5180 MHz')")
        assert 'Unknown' in page.locator('#wifiDetails').inner_text(), 'AP mode must not invent RSSI'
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
        assert page.locator('#wifiRetriesChart').get_attribute('aria-label').startswith('TX retries per observed interval')
        page.locator('#wifiSampleDetails summary').click()
        assert page.locator('#wifiSampleRows tr').count()>=2
        assert 'Z' in page.locator('#wifiSampleRows tr').first.locator('td').first.inner_text()
        assert '+3' in page.locator('#wifiSampleRows').inner_text(), 'source retry increment must appear in accessible sample ledger'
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
        actions_mode[0] = 'advertised'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/actions'):
            page.locator('#reloadActions').click()
        page.locator('#action-reconnect-phone').wait_for(state='visible')
        page.wait_for_function("() => !document.querySelector('#action-reconnect-phone')?.disabled")
        assert page.locator('#action-reboot-dongle').is_disabled(), 'unadvertised reboot must stay disabled'
        page.locator('#action-reconnect-phone').click()
        assert page.locator('#action-reconnect-phone').inner_text().startswith('Confirm ')
        assert not action_writes, 'first click must never issue a command'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/actions/reconnect-phone'):
            page.locator('#action-reconnect-phone').click()
        assert action_writes == ['/api/v1/actions/reconnect-phone']
        assert page.locator('#action-reconnect-phone').is_disabled(), 'accepted command must not retry'
        actions_mode[0] = 'unavailable'
        wifi_mode[0] = 'unavailable'; firmware_mode[0] = 'unavailable'
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/diagnostics/wifi'):
            page.locator('#reloadWifi').click()
        with page.expect_response(lambda r: urlsplit(r.url).path == '/api/v1/firmware'):
            page.locator('#reloadFirmware').click()
        page.wait_for_function("() => document.querySelector('#wifiDetails')?.children.length === 0")
        page.wait_for_function("() => document.querySelector('#firmwareDetails')?.children.length === 0")
        # Export must work on plain HTTP without secure-context clipboard APIs.
        # The resulting local file contains only allowlisted, validated fields.
        with page.expect_download(timeout=7000) as info:
            page.locator("#downloadReport").click()
        downloaded = info.value
        export = json.loads(Path(downloaded.path()).read_text())
        assert export["report_version"] == 1 and export["status"]["engine"] == "available"
        assert export["system"] is None and export["headunit"] is None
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
        settings_mode[0] = "locked"
        with page.expect_response(lambda r: urlsplit(r.url).path == "/props"):
            page.locator("#reloadSettings").click()
        page.locator("#settingsLocked").wait_for(state="visible")
        assert page.locator("#settings form.setting:visible").count() == 0
        assert not page.locator("#settingsEditor").is_visible()
        # Both optional diagnostics work when present and fail closed again
        # if a subsequent request is unavailable, without stale counters.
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
        page.wait_for_function("() => document.querySelector('#systemDiagnostics').children.length === 0")
        page.wait_for_function("() => document.querySelector('#headunitDiagnostics').children.length === 0")
        def refresh_status(mode: str, healthy: bool):
            status_mode[0] = mode
            # Reset the status label so successive negative cases cannot pass
            # solely because the preceding case already showed Unavailable.
            page.locator("#statusMessage").evaluate("e => e.textContent = 'Pending test response'")
            with page.expect_response(
                lambda response: urlsplit(response.url).path == "/api/v1/status",
                timeout=7000,
            ) as reply:
                page.locator("#reloadStatus").click()
            assert reply.value.status == (200 if mode != "unavailable" else 503)
            expected = "Connected to status service" if healthy else "Live status unavailable"
            page.wait_for_function(
                "expected => document.querySelector('#statusMessage')?.textContent.includes(expected)",
                arg=expected,
                timeout=7000,
            )
            assert page.locator("#report").is_visible() == healthy, (mode, healthy)

        refresh_status("unavailable", False)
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
        # Identifiers are strictly opt-in and never coupled to anonymous slot
        # availability. Backend source absent => nothing displayed, no leak.
        assert not identifier_requests
        page.locator('#phoneIdentityDisclosure summary').click()
        assert all(page.locator('#'+button).evaluate('e => e.getBoundingClientRect().height')>=44
            for button in ('showPhoneIdentifiersNow','showPhoneIdentifiersAlways','hidePhoneIdentifiers'))
        with page.expect_response(lambda r: urlsplit(r.url).path=='/api/v1/phones/identifiers'):
            page.locator('#showPhoneIdentifiersNow').click()
        assert len(identifier_requests)==1
        page.wait_for_function("() => document.querySelector('#phoneIdentifiersMessage')?.textContent.includes('unavailable')")
        assert page.locator('#phoneIdentifiersData').is_hidden()
        assert 'never echo' not in page.locator('body').inner_text()
        assert page.evaluate("localStorage.getItem('catplay.phone_identifiers.show_every_time.v1')") is None
        identifier_mode[0]='fresh'
        with page.expect_response(lambda r: urlsplit(r.url).path=='/api/v1/phones/identifiers'):
            page.locator('#showPhoneIdentifiersNow').click()
        page.wait_for_function("() => document.querySelector('#phoneIdentifiersData')?.children.length === 1")
        assert 'Sample <img src=x onerror=alert(1)>' in page.locator('#phoneIdentifiersData').inner_text()
        assert page.locator('#phoneIdentifiersData img').count()==0, 'identifier must be inert text'
        assert '00:11:22:AA:bb:CC' in page.locator('#phoneIdentifiersData').inner_text()
        assert page.evaluate("localStorage.getItem('catplay.phone_identifiers.show_every_time.v1')") is None
        page.locator('#hidePhoneIdentifiers').click()
        assert page.locator('#phoneIdentifiersData').is_hidden()
        assert page.locator('#phoneIdentifiersData .identity-slot').count()==0
        assert page.evaluate("localStorage.getItem('catplay.phone_identifiers.show_every_time.v1')") is None
        # Explicit remember saves ONLY the string 'always', never source data.
        with page.expect_response(lambda r: urlsplit(r.url).path=='/api/v1/phones/identifiers'):
            page.locator('#showPhoneIdentifiersAlways').click()
        page.wait_for_function("() => document.querySelector('#phoneIdentifiersData')?.children.length === 1")
        assert page.evaluate("localStorage.getItem('catplay.phone_identifiers.show_every_time.v1')") == 'always'
        prior_identifiers=len(identifier_requests)
        with page.expect_response(lambda r: urlsplit(r.url).path=='/api/v1/phones/identifiers'):
            page.reload(wait_until='domcontentloaded')
        page.wait_for_function("() => document.querySelector('#phoneIdentifiersData')?.children.length === 1")
        assert len(identifier_requests)==prior_identifiers+1, 'remembered consent permits one request per new visit'
        assert page.evaluate("Object.keys(localStorage)") == ['catplay.phone_identifiers.show_every_time.v1']
        assert page.locator('#phoneIdentityDisclosure').evaluate('e => e.open'), 'remembered choice opens disclosure panel on each visit'
        page.locator('#hidePhoneIdentifiers').click()
        assert page.evaluate("localStorage.getItem('catplay.phone_identifiers.show_every_time.v1')") is None
        previous=len(identifier_requests)
        page.reload(wait_until='domcontentloaded')
        page.wait_for_function("() => document.querySelector('#statusMessage')?.textContent.includes('Connected to status service')")
        assert len(identifier_requests)==previous, 'Hide/reset must prevent future automatic disclosure'
        assert page.locator('#phoneIdentifiersData .identity-slot').count()==0
        # Real compiled JS race acceptance: an old, never-settling identity
        # request must not strand Show controls on disconnect, and a late
        # reply must not overtake the next explicit observation.
        page.evaluate("""() => {
          const race={calls:[],oldResult:null,newResult:null};
          const transport=() => new Promise(resolve=>race.calls.push(resolve));
          race.session=window.CatPlayPhoneIdentifiers.init(document,transport,window.localStorage,Date.now,window);
          race.session.status({links:{phone_session:'connected'}});
          race.old=race.session.reveal();
          race.old.then(value=>{race.oldResult=value;});
          race.reply=name=>({ok:true,status:200,text:async()=>JSON.stringify({
            schema_version:1,sampled_at:new Date().toISOString(),
            phones:[{slot:1,name,model:null,bluetooth_mac:null,wifi_mac:null,device_id:null}]
          })});
          window.__identityRace=race;
        }""")
        assert page.locator('#showPhoneIdentifiersNow').is_disabled()
        page.evaluate("() => window.__identityRace.session.status(null)")
        assert page.locator('#showPhoneIdentifiersNow').is_enabled(), 'canceled request must immediately restore Show now'
        assert page.locator('#showPhoneIdentifiersAlways').is_enabled(), 'canceled request must immediately restore Show every time'
        page.evaluate("""() => {
          const r=window.__identityRace;
          r.session.status({links:{phone_session:'connected'}});
          r.newer=r.session.reveal();r.newer.then(value=>{r.newResult=value;});
          r.calls[0](r.reply('Old stale observation'));
        }""")
        page.wait_for_function("() => window.__identityRace.oldResult===false")
        assert page.locator('#showPhoneIdentifiersNow').is_disabled(), 'old finalizer cannot enable newer pending request'
        assert page.locator('#phoneIdentifiersData .identity-slot').count()==0, 'late abandoned identity must never render'
        page.evaluate("() => window.__identityRace.calls[1](window.__identityRace.reply('New observed phone'))")
        page.wait_for_function("() => window.__identityRace.newResult===true")
        assert page.locator('#showPhoneIdentifiersNow').is_enabled()
        assert 'New observed phone' in page.locator('#phoneIdentifiersData').inner_text()
        assert 'Old stale observation' not in page.locator('#phoneIdentifiersData').inner_text()
        page.locator('#hidePhoneIdentifiers').click()
        assert page.locator('#phoneIdentifiersData .identity-slot').count()==0
        assert {path for _, path, _ in seen} == {
            "/", script_url, "/props", "/api/v1/status", "/prop/video_fps", "/prop/ssh_enabled",
            "/api/v1/diagnostics/system", "/api/v1/diagnostics/headunit",
            "/api/v1/diagnostics/wifi", "/api/v1/firmware", "/api/v1/actions",
            "/api/v1/events", "/api/v1/actions/reconnect-phone",
            "/api/v1/diagnostics/usb", "/api/v1/diagnostics/audio",
            "/api/v1/diagnostics/health", "/api/v1/diagnostics/recovery",
            "/api/v1/diagnostics/audio/pipeline",
            "/api/v1/phones", "/api/v1/phones/select", "/api/v1/phones/identifiers",
        }, seen
        assert sum(method == "PUT" for method, _, _ in seen) == 2, seen
        assert sum(method == 'POST' for method,_,_ in seen) == 2 + len(identifier_requests), seen
        print(f"PASS {engine} SPA {width}x{height}: redacted download, explicit one-PUT settings, 403 lock, fail-closed status/recovery, no overflow/unknown URLs")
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
