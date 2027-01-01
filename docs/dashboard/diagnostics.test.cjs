'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { validateSystem, validateHeadunit, renderSystem, renderHeadunit, init, MAX_RESPONSE } = require('./diagnostics.js');
const system = () => ({
  schema_version: 1,
  sampled_at: new Date().toISOString(),
  mem_total_bytes: 536870912,
  mem_available_bytes: 268435456,
  swap_total_bytes: 0,
  swap_free_bytes: 0,
  process_rss_bytes: 31457280,
  process_rss_peak_bytes: 33030144,
  uptime_seconds: 180,
  load_1: 0.3,
  load_5: 1.2,
  load_15: 2.0,
});
const controls = () => ({
  alt_screen: true,
  hevc: false,
  view_areas: false,
  corner_masks: false,
  vehicle_state_protocol: true,
  session_management: false,
});
const headunit = () => ({
  schema_version: 1,
  car_observed_at: new Date().toISOString(),
  displays: [{
    width_px: 800, height_px: 480, max_fps: 30,
    input: {
      knob: true, low_fidelity_touch: false, high_fidelity_touch: true,
      touchpad: false, primary_input_device: 'touch_screen',
    },
  }],
  displays_truncated: false,
  hid_devices_count: 2,
  hid_devices_truncated: false,
  car_enabled: controls(),
  phone_negotiated: null,
});
class Element {
  constructor(type = 'div') { this.tag = type; this.textContent = ''; this.children = []; this.events = new Map(); }
  replaceChildren() { this.children = []; }
  append(...children) { this.children.push(...children); }
  addEventListener(name, cb) { this.events.set(name, cb); }
  setAttribute(name, value) { (this.attributes ||= {})[name] = value; }
  set innerHTML(_) { throw new Error('Unsafe HTML'); }
}
function document() {
  const byId = new Map();
  return {
    createElement: (type) => new Element(type),
    getElementById: (id) => {
      if (!byId.has(id)) byId.set(id, new Element());
      return byId.get(id);
    },
  };
}
const response = (body, ok = true) => ({ ok, text: async () => body });
const flush = () => new Promise((resolve) => setImmediate(resolve));

test('strict system DTO and units match Rust sampler without made-up fields', () => {
  const d = system();
  assert.deepEqual(validateSystem(JSON.stringify(d)), d);
  d.mem_available_bytes = null;
  d.load_1 = null;
  assert.equal(validateSystem(JSON.stringify(d)).mem_available_bytes, null);
  const doc = document();
  renderSystem(d, doc);
  const panels = doc.getElementById('systemDiagnostics').children;
  assert.equal(panels.length, 2);
  assert.equal(panels[0].children[1].children[1].textContent, '512.0 MiB');
  assert.equal(panels[0].children[2].children[1].textContent, 'Unknown');
  assert.equal(panels[1].children[1].children[1].textContent, '180s');
  assert.equal(panels[0].children.some((child) => child.className === 'resource-gauge'), false, 'unknown RAM must not draw a gauge');
});

test('system rejects malformed, secret-bearing and dangerous numeric fields', () => {
  const cases = [
    (d) => { d.schema_version = 2; },
    (d) => { d.secret = 'DO_NOT_RENDER'; },
    (d) => { d.mem_total_bytes = -1; },
    (d) => { d.mem_total_bytes = 1.5; },
    (d) => { d.mem_total_bytes = '512MB'; },
    (d) => { d.process_rss_bytes = 2 ** 60; },
    (d) => { d.load_5 = -0.2; },
    (d) => { d.load_5 = 100001; },
    (d) => { d.sampled_at = '2026-02-30T00:00:00Z'; },
  ];
  for (const mutation of cases) {
    const d = system(); mutation(d);
    assert.throws(() => validateSystem(JSON.stringify(d)), /Invalid/);
  }
  assert.throws(() => validateSystem('x'.repeat(MAX_RESPONSE + 1)), /Invalid/);
});

test('headunit capabilities separate actual car flags and phone negotiation', () => {
  const raw = headunit();
  const d = validateHeadunit(JSON.stringify(raw));
  assert.equal(d.car_enabled.vehicle_state_protocol, true);
  assert.equal(d.phone_negotiated, null);
  const doc = document();
  renderHeadunit(d, doc);
  const panels = doc.getElementById('headunitDiagnostics').children;
  assert.equal(panels.length, 3);
  assert.equal(panels[0].children[2].children[1].textContent, '2');
  assert.equal(panels[1].children[2].children[1].textContent, 'Not negotiated');
  assert.equal(panels[2].children[1].children[1].textContent, '800 × 480');
  assert.equal(panels[2].children[3].children[1].textContent, 'Touch Screen');
  raw.phone_negotiated = { ...controls(), alt_screen: false };
  assert.equal(validateHeadunit(JSON.stringify(raw)).phone_negotiated.alt_screen, false);
});

test('headunit payload rejects identifiers, rogue data, bad flags and invalid display sizes', () => {
  const cases = [
    (d) => { d.deviceID = 'SECRET'; },
    (d) => { d.displays[0].uuid = 'SECRET'; },
    (d) => { d.displays[0].input.coordinate = [3, 5]; },
    (d) => { d.displays[0].input.knob = 'true'; },
    (d) => { d.displays[0].input.primary_input_device = '<script>'; },
    (d) => { d.displays[0].max_fps = 300; },
    (d) => { d.displays[0].width_px = -3; },
    (d) => { d.car_enabled.vehicle_state_protocol = 'observed'; },
    (d) => { d.displays_truncated = 1; },
    (d) => { d.hid_devices_count = 65; },
    (d) => { d.car_observed_at = 'not-a-date'; },
    (d) => { d.displays = Array(5).fill(d.displays[0]); },
  ];
  for (const mutation of cases) {
    const d = headunit(); mutation(d);
    assert.throws(() => validateHeadunit(JSON.stringify(d)), /Invalid/);
  }
});

test('optional same-origin diagnostics endpoints render actual values, no write methods', async () => {
  const doc = document(), urls = [];
  const network = async (url, options) => {
    urls.push([url, options]);
    if (url === '/api/v1/diagnostics/system') return response(JSON.stringify(system()));
    if (url === '/api/v1/diagnostics/headunit') return response(JSON.stringify(headunit()));
    throw Error('Unexpected URL');
  };
  let timer = null;
  const clocks = { setInterval: (cb) => { timer = cb; return 1; }, clearInterval: () => { timer = null; } };
  const reader = init(doc, network, clocks);
  await flush();
  assert.equal(urls.length, 2);
  assert.equal(doc.getElementById('systemDiagnostics').children.length, 2);
  const memCard = doc.getElementById('systemDiagnostics').children[0];
  const gauge = memCard.children.at(-1);
  assert.equal(gauge.className, 'resource-gauge');
  assert.match(gauge.children[0].textContent, /50% \(estimate\)/);
  assert.equal(gauge.children[1].value, 50);
  assert.equal(doc.getElementById('headunitDiagnostics').children.length, 3);
  for (const [, options] of urls) {
    assert.equal(options.method, 'GET');
    assert.equal(options.redirect, 'error');
    assert.equal(options.credentials, 'same-origin');
    assert.equal(options.cache, 'no-store');
  }
  assert.equal(typeof timer, 'function');
  reader.stop();
  assert.equal(timer, null);
});

test('missing backend and stale data keep panels, marked stale', async () => {
  const doc = document();
  let mode = 200;
  const network = async (url) => {
    if (mode !== 200 && mode !== 'stale') return { ok: false, status: mode };
    const d = url.endsWith('/system') ? system() : headunit();
    if (mode === 'stale') d[url.endsWith('/system') ? 'sampled_at' : 'car_observed_at'] = '2025-01-01T00:00:00Z';
    return response(JSON.stringify(d));
  };
  const reader = init(doc, network, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  for (const result of [404, 503, 'stale']) {
    mode = result;
    await reader.system();
    await reader.headunit();
    for (const id of ['systemDiagnostics', 'headunitDiagnostics']) {
      assert.ok(doc.getElementById(id).children.length > 0);
      assert.match(doc.getElementById(id+'Message').textContent,
        result === 'stale' ? /^Stale \(last seen/ : new RegExp(`^Stale.*${result}`));
    }
  }
  reader.stop();
});

test('diagnostic panel script only uses fixed endpoints and safe DOM text', () => {
  const script = fs.readFileSync(path.join(__dirname, 'diagnostics.js'), 'utf8');
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  assert.match(html, /src="\.\/spa-entry\.ts"/);
  assert.ok(fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8').includes('./diagnostics.js'));
  assert.match(html, /id="systemDiagnostics"/);
  assert.match(html, /id="headunitDiagnostics"/);
  assert.match(html, /connect-src 'self'/);
  assert.doesNotMatch(script, /\.innerHTML\s*=|\beval\s*\(|\blocalStorage\b|\bWebSocket\b/);
  assert.doesNotMatch(script, /method:\s*'PUT'|method:\s*'POST'/);
});

test('epoch timestamps compare against response Date rather than browser clock', async () => {
  const doc = document();
  let header = 'Thu, 01 Jan 1970 00:00:30 GMT';
  let stale = false;
  const network = async (url) => {
    const d = url.endsWith('/system') ? system() : headunit();
    const stamp = stale ? '1970-01-01T00:00:00Z' : '1970-01-01T00:00:30Z';
    if (url.endsWith('/system')) d.sampled_at = stamp;
    else d.car_observed_at = stamp;
    return {
      ok: true,
      headers: { get: (name) => name === 'date' ? header : null },
      text: async () => JSON.stringify(d),
    };
  };
  const reader = init(doc, network, { setInterval: () => 1, clearInterval() {} });
  await flush();
  assert.ok(doc.getElementById('systemDiagnostics').children.length > 0);
  assert.ok(doc.getElementById('headunitDiagnostics').children.length > 0);
  stale = true;
  header = 'Thu, 01 Jan 1970 00:01:31 GMT';
  await reader.system();
  await reader.headunit();
  assert.ok(doc.getElementById('systemDiagnostics').children.length > 0);
  assert.ok(doc.getElementById('headunitDiagnostics').children.length > 0);
  assert.match(doc.getElementById('systemDiagnosticsMessage').textContent, /Stale \(last seen 91s ago\)/);
  reader.stop();
});

test('a stale head-unit observation stays on the panel, marked, and is retained for export', async () => {
  const shared = require('./device-response.js');
  shared.forget();
  const doc = document();
  const old = { ...headunit(), car_observed_at: new Date(Date.now() - 120000).toISOString() };
  const reader = init(doc, async (url) => response(JSON.stringify(url.endsWith('/system') ? system() : old)),
    { setInterval: () => 1, clearInterval() {} });
  await flush();
  assert.ok(doc.getElementById('headunitDiagnostics').children.length > 0);
  assert.match(doc.getElementById('headunitDiagnosticsMessage').textContent, /^Stale \(last seen 2m ago\)/);
  assert.ok(shared.retained('headunit').ageMs >= 120000);
  reader.stop();
});

test('a panel 403 evicts page memory, so a later support export omits the section', async () => {
  const shared = require('./device-response.js');
  const { makeReport } = require('./support.js');
  shared.forget();
  const doc = document();
  let denied = false;
  const reader = init(doc, async (url) => {
    if (denied && url.endsWith('/headunit')) return { ok: false, status: 403 };
    const d = url.endsWith('/system') ? system() : headunit();
    d[url.endsWith('/system') ? 'sampled_at' : 'car_observed_at'] = new Date().toISOString();
    return response(JSON.stringify(d));
  }, { setInterval: () => 1, clearInterval() {} });
  await flush();
  const apis = { diagnostics: require('./diagnostics.js') };
  const report = () => makeReport({}, Date.now(), apis);
  assert.equal(report().headunit.source, 'page_memory');
  denied = true;
  await reader.headunit();
  assert.equal(shared.retained('headunit'), null);
  assert.equal(report().headunit, null);
  assert.equal(report().freshness.headunit, undefined);
  assert.equal(report().system.sampled_at !== undefined, true, 'other sections stay retained');
  reader.stop();
});
