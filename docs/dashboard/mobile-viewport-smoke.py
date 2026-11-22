#!/usr/bin/env python3
"""Optional real browser check for CatPlay admin layout.

Requires an existing Python playwright installation with a Chromium binary;
not needed for Node tests. No server, dongle, firmware or network access.
The script deliberately supplies sample form controls to exercise mobile CSS
without hitting the unimplemented firmware routes.
"""
from __future__ import annotations

from pathlib import Path
import argparse
import os


def main() -> None:
    from playwright.sync_api import sync_playwright  # optional dependency

    args = argparse.ArgumentParser(description="Offline mobile layout validation for CatPlay static HTML")
    args.add_argument("--screenshots", type=Path, help="Save static CSS/layout screenshots to this directory")
    opts = args.parse_args()
    if opts.screenshots:
        opts.screenshots.mkdir(parents=True, exist_ok=True)

    html = Path(__file__).with_name("admin.html").read_text(encoding="utf-8")
    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True, executable_path=os.environ.get("CHROMIUM_BIN") or None)
        try:
            for width, height in ((320, 694), (390, 844), (768, 1024), (1280, 800)):
                page = browser.new_page(viewport={"width": width, "height": height})
                page.set_content(html, wait_until="domcontentloaded")
                page.evaluate("""() => {
                    const area = document.getElementById('settings');
                    for (const [name, value] of [
                        ['wifi_channel', '6'],
                        ['touchscreen_primary_input_configuration', 'Touch screen'],
                        ['carplay_alt_screen_enabled', 'Enabled']
                    ]) {
                        const form = document.createElement('form');
                        form.className = 'setting';
                        const label = document.createElement('label');
                        label.className = 'setting-name';
                        label.textContent = name;
                        const field = document.createElement('input');
                        field.value = value;
                        const save = document.createElement('button');
                        save.textContent = 'Save';
                        const result = document.createElement('span');
                        result.className = 'setting-result';
                        form.append(label, field, save, result);
                        area.append(form);
                    }
                }""")
                values = page.evaluate("""() => ({
                    scrollWidth: document.documentElement.scrollWidth,
                    clientWidth: document.documentElement.clientWidth,
                    nav: getComputedStyle(document.querySelector('.section-nav')).position,
                    columns: getComputedStyle(document.querySelector('.panels')).gridTemplateColumns,
                    fontSize: parseFloat(getComputedStyle(document.querySelector('#settingsFilter')).fontSize),
                    buttons: [...document.querySelectorAll('button')].map(x => x.getBoundingClientRect().height),
                    inputs: [...document.querySelectorAll('input')].map(x => x.getBoundingClientRect().height),
                    settingDisplay: getComputedStyle(document.querySelector('form.setting')).display,
                })""")
                hidden_display = page.evaluate("""() => {
                    const first = document.querySelector('form.setting');
                    first.hidden = true;
                    const actual = getComputedStyle(first).display;
                    first.hidden = false;
                    return actual;
                }""")
                assert values["scrollWidth"] <= values["clientWidth"], (width, values)
                assert values["nav"] == "sticky", (width, values)
                assert values["fontSize"] >= 16, (width, values)
                assert all(v >= 44 for v in values["buttons"]), (width, values)
                assert all(v >= 44 for v in values["inputs"]), (width, values)
                assert ("repeat(2" in values["columns"]) == (width >= 600), (width, values)
                assert values["settingDisplay"] == "grid", (width, values)
                assert hidden_display == "none", (width, hidden_display)
                if opts.screenshots:
                    # CSS/layout fixture only. These are NOT live device values.
                    page.screenshot(path=str(opts.screenshots / f"admin-layout-{width}.png"), full_page=True)
                print(f"PASS viewport {width}x{height}, no page overflow, 44px targets, mobile-first columns")
                page.close()
        finally:
            browser.close()


if __name__ == "__main__":
    main()
