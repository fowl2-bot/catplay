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
    print("PASS firmware asset parity: six variant files, SHA-256 and manifest identical")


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

        def serve(route):
            request = route.request
            url = urlsplit(request.url)
            path = url.path
            seen.append((request.method, path, url.hostname))
            if url.scheme != "http" or url.hostname != "catplay.test" or request.method != "GET":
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
            elif path == "/props":
                route.fulfill(status=403, content_type="application/json", body=b'{"secret_not_for_dom":"must not echo"}')
            elif path in ("/api/v1/diagnostics/system", "/api/v1/diagnostics/headunit"):
                route.fulfill(status=503, content_type="application/json", body=b'{"error":"unavailable"}')
            else:
                errors.append((request.method, request.url))
                route.fulfill(status=404, content_type="text/plain", body="unknown route")

        page.route("**/*", serve)
        page.goto(TEST_ORIGIN + "/", wait_until="domcontentloaded")
        page.wait_for_function("() => document.querySelector('#statusMessage')?.textContent.includes('Connected to status service')", timeout=7000)
        page.wait_for_function("() => document.querySelector('#settingsMessage')?.textContent.includes('Settings locked')", timeout=7000)
        page.wait_for_function("() => document.querySelector('#systemDiagnosticsMessage')?.textContent.includes('unavailable or stale')", timeout=7000)
        page.wait_for_function("() => document.querySelector('#headunitDiagnosticsMessage')?.textContent.includes('unavailable')", timeout=7000)
        assert page.locator("#report").is_visible(), "compiled JS did not render live status"
        assert page.locator("#settings").locator("form").count() == 0, "locked settings exposed controls"
        assert page.locator("#settingsFilter").is_disabled(), "locked settings enabled filter"
        assert "must not echo" not in page.locator("body").inner_text(), "untrusted backend error leaked"
        metrics = page.evaluate("""() => ({
            clientWidth: document.documentElement.clientWidth,
            scrollWidth: document.documentElement.scrollWidth,
            inputFont: parseFloat(getComputedStyle(document.querySelector('#settingsFilter')).fontSize),
            controls: [...document.querySelectorAll('button')].map(e => e.getBoundingClientRect().height),
            nav: getComputedStyle(document.querySelector('.section-nav')).position,
        })""")
        assert metrics["scrollWidth"] <= metrics["clientWidth"], (width, metrics)
        assert metrics["inputFont"] >= 16 and all(x >= 44 for x in metrics["controls"]), (width, metrics)
        assert metrics["nav"] == "sticky"
        if screenshot_dir is not None:
            page.screenshot(path=str(screenshot_dir / f"compiled-spa-{engine}-{width}.png"), full_page=True)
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
        car_usb = page.locator("#panels .metric").filter(has_text="Car USB session").locator(".value")
        car_usb.get_by_text("Unknown", exact=True).wait_for(timeout=7000)
        assert car_usb.inner_text() == "Unknown", "unobserved USB incorrectly inferred as connected"
        # Even HTTP 200 is not proof of live state: reject old clocks, future
        # clocks, invalid schema and attacker-controlled unexpected fields.
        for mode in ("stale", "future", "invalid_schema", "extra_key", "malformed"):
            refresh_status(mode, False)
            assert "UNTRUSTED-NOT-FOR-UI" not in page.locator("body").inner_text(), f"{mode} leaked raw input"
        refresh_status("fresh", True)
        assert not errors, f"unexpected network routes or methods: {errors}"
        assert {path for _, path, _ in seen} == {
            "/", script_url, "/props", "/api/v1/status",
            "/api/v1/diagnostics/system", "/api/v1/diagnostics/headunit",
        }, seen
        print(f"PASS {engine} compiled SPA {width}x{height}: 403 locked; 503/stale/future/schema/malformed fail-closed+recover; unknown remains unknown; no overflow/network")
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
