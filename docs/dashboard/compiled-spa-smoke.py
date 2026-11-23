#!/usr/bin/env python3
"""Offline Chromium acceptance of the *actual Vite+ dist*, not source HTML.

Requires a development-host playwright Python package and Chromium. Routes
are fulfilled entirely from immutable bytes or synthetic local fixtures: no
listener, dongle, physical network, credential, or firmware write is involved.

Build first: npm run build
Run: python3 compiled-spa-smoke.py [--firmware-assets /path/to/web/assets]
Optional: --screenshots /tmp/catplay-e2e
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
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


def sample_status() -> bytes:
    data = json.loads((ROOT / "sample-status-v1.json").read_text())
    now = datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")
    data["captured_at"] = now
    data["source"]["last_transition_at"] = now
    return json.dumps(data, separators=(",", ":")).encode("utf8")


def test_browser(browser, files: dict[str, bytes], screenshot_dir: Path | None) -> None:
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
                if status_mode[0] == "fresh":
                    route.fulfill(status=200, content_type="application/json", body=sample_status())
                else:
                    route.fulfill(status=503, content_type="application/json", body=b'{"error":"unavailable"}')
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
            page.screenshot(path=str(screenshot_dir / f"compiled-spa-{width}.png"), full_page=True)
        status_mode[0] = "unavailable"
        page.locator("#reloadStatus").click()
        page.wait_for_function("() => document.querySelector('#statusMessage')?.textContent.includes('Live status unavailable')", timeout=7000)
        assert not page.locator("#report").is_visible(), "cached status left visible after 503"
        status_mode[0] = "fresh"
        page.locator("#reloadStatus").click()
        page.wait_for_function("() => document.querySelector('#statusMessage')?.textContent.includes('Connected to status service')", timeout=7000)
        assert page.locator("#report").is_visible(), "status failed to recover"
        assert not errors, f"unexpected network routes or methods: {errors}"
        assert {path for _, path, _ in seen} == {
            "/", script_url, "/props", "/api/v1/status",
            "/api/v1/diagnostics/system", "/api/v1/diagnostics/headunit",
        }, seen
        print(f"PASS compiled SPA {width}x{height}: real JS render, 403 lock, 503 fail-closed/recover, no overflow/network")
        context.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--firmware-assets", type=Path, help="Read-only firmware asset directory to verify exact pin")
    parser.add_argument("--screenshots", type=Path, help="Save simulated browser screenshots here")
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
        browser = p.chromium.launch(headless=True, executable_path=os.environ.get("CHROMIUM_BIN") or None)
        try:
            test_browser(browser, files, options.screenshots)
        finally:
            browser.close()


if __name__ == "__main__":
    main()
