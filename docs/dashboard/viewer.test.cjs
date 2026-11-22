'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { validateSnapshot, buildModel, render, init, MAX_INPUT } = require('./viewer.js');
const base = fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8');
const sample = () => structuredClone(JSON.parse(base));
const load = (obj) => validateSnapshot(JSON.stringify(obj));

test('committed, time-independent sample is a valid v1 snapshot', () => {
  const result = validateSnapshot(base);
  assert.equal(result.schema_version, 1);
  assert.equal(result.displays.alternate, 'active');
  assert.equal(result.displays.main, 'inactive');
  assert.equal(result.links.wifi, 'unknown');
});

test('fresh, stale and clock mismatch are independent of source availability', () => {
  const data = load(sample());
  const captured = Date.parse(data.captured_at);
  assert.equal(buildModel(data, captured + 59999).freshness, 'fresh');
  assert.equal(buildModel(data, captured + 60001).freshness, 'stale');
  assert.equal(buildModel(data, captured - 5001).freshness, 'clock_mismatch');
  data.source.availability = 'unavailable';
  assert.equal(buildModel(data, captured + 100).freshness, 'fresh');
  assert.equal(data.links.car_usb, 'connected'); // never infer links from source status
});

test('unknown, unavailable, disconnected and nonactive displays remain distinct', () => {
  for (const value of ['unknown', 'unavailable', 'disconnected', 'connecting', 'paired', 'connected']) {
    const data = sample(); data.links.car_usb = value;
    assert.equal(load(data).links.car_usb, value);
  }
  for (const value of ['unknown', 'unsupported', 'inactive', 'offered', 'negotiated', 'active']) {
    const data = sample(); data.displays.main = value;
    assert.equal(load(data).displays.main, value);
    assert.equal(load(data).displays.alternate, 'active');
  }
});

test('nullable platform, acceptance and revisions are retained, not guessed', () => {
  const data = load(sample());
  assert.deepEqual(Object.values(data.acceptance), [null, null, null]);
  assert.deepEqual(Object.values(data.platform), [null, null, null, null]);
  assert.equal(data.revisions.firmware, null);
  for (const field of Object.keys(data.acceptance)) {
    const current = sample(); current.acceptance[field] = true;
    assert.equal(load(current).acceptance[field], true);
    current.acceptance[field] = false;
    assert.equal(load(current).acceptance[field], false);
  }
});

test('closed allowlist rejects unknown nested or root keys including secrets', () => {
  for (const [group, key] of [[null, 'password'], ['source', 'raw_error'], ['links', 'mac'], ['platform', 'serial'], ['last_error', 'message']]) {
    const data = sample(); (group === null ? data : data[group])[key] = 'SECRET_SUPPLIED_INPUT';
    assert.throws(() => load(data), /Invalid or unsupported/);
  }
});

test('rejects forged enums, arbitrary error strings and identifier leakage', () => {
  const bad = [
    (d) => { d.schema_version = 2; },
    (d) => { d.source.availability = 'online'; },
    (d) => { d.displays.main = 'streaming'; },
    (d) => { d.links.wifi = true; },
    (d) => { d.last_error.code = 'RAW: password=secret'; },
    (d) => { d.revisions.engine = '<img src=x>'; },
    (d) => { d.last_error.origin = 'network'; },
  ];
  for (const mutate of bad) { const d = sample(); mutate(d); assert.throws(() => load(d)); }
});

test('rejects invalid capability bounds, timestamps and acceptance types', () => {
  const bad = [
    (d) => { d.displays.negotiated.max_fps = 241; },
    (d) => { d.displays.negotiated.width_px = -1; },
    (d) => { d.displays.negotiated.height_px = 800.2; },
    (d) => { d.platform.ram_bytes = 2 ** 50; },
    (d) => { d.acceptance.recovery_verified = 'yes'; },
    (d) => { d.captured_at = '2025-02-30T00:00:00Z'; },
    (d) => { d.source.last_transition_at = 'tomorrow'; },
  ];
  for (const mutate of bad) { const d = sample(); mutate(d); assert.throws(() => load(d)); }
});

test('rejects malformed, oversized and non-object input without echoing it', () => {
  assert.throws(() => validateSnapshot('{"pin":"SECRET"'), /Invalid or unsupported/);
  assert.throws(() => validateSnapshot('x'.repeat(MAX_INPUT + 1)), /Invalid or unsupported/);
  assert.throws(() => validateSnapshot('[]'), /Invalid or unsupported/);
});

test('rendering creates text nodes only and leaves source and freshness separate', () => {
  class Element {
    constructor() { this.children = []; this.hidden = true; this.textContent = ''; }
    append(...children) { this.children.push(...children); }
    replaceChildren() { this.children = []; }
    set innerHTML(_) { throw new Error('Unsafe HTML rendering'); }
  }
  const elements = new Map();
  const doc = {
    createElement: () => new Element(),
    getElementById: (id) => { if (!elements.has(id)) elements.set(id, new Element()); return elements.get(id); },
  };
  const data = load(sample());
  const model = render(data, doc, Date.parse(data.captured_at) + 62000);
  assert.equal(model.freshness, 'stale');
  assert.equal(doc.getElementById('availability').textContent, 'Available');
  assert.equal(doc.getElementById('freshness').textContent, 'Stale');
  assert.equal(doc.getElementById('report').hidden, false);
  assert.equal(doc.getElementById('panels').children.length, 6);
  const linkPanel = doc.getElementById('panels').children[0];
  assert.equal(linkPanel.children[1].children[1].textContent, 'Connected');
});

test('viewer is local-only: no dynamic HTML, network APIs or persistence', () => {
  const source = fs.readFileSync(path.join(__dirname, 'viewer.js'), 'utf8');
  const html = fs.readFileSync(path.join(__dirname, 'viewer.html'), 'utf8');
  for (const pattern of [/\bfetch\s*\(/, /\bXMLHttpRequest\b/, /\bWebSocket\b/, /\blocalStorage\b/, /\.innerHTML\s*=/, /\beval\s*\(/]) {
    assert.equal(pattern.test(source), false, String(pattern));
  }
  assert.match(html, /connect-src 'none'/);
  assert.doesNotMatch(html, /https?:\/\//);
});


test('paste and file input work offline; invalid replacement fails closed', async () => {
  class Element {
    constructor() { this.children = []; this.hidden = true; this.textContent = ''; this.value = ''; this.events = new Map(); }
    append(...children) { this.children.push(...children); }
    replaceChildren() { this.children = []; }
    addEventListener(name, handler) { this.events.set(name, handler); }
  }
  const elements = new Map();
  const doc = {
    createElement: () => new Element(),
    getElementById: (id) => { if (!elements.has(id)) elements.set(id, new Element()); return elements.get(id); },
  };
  const timer = init(doc);
  try {
    const paste = doc.getElementById('loadPaste').events.get('click');
    doc.getElementById('jsonInput').value = base;
    paste();
    assert.equal(doc.getElementById('report').hidden, false);
    doc.getElementById('jsonInput').value = '{"password":"secret"}';
    paste();
    assert.equal(doc.getElementById('report').hidden, true);
    assert.doesNotMatch(doc.getElementById('error').textContent, /secret|password/i);
    const file = doc.getElementById('snapshotFile').events.get('change');
    await file({ target: { files: [{ size: 700, text: async () => base }] } });
    assert.equal(doc.getElementById('report').hidden, false);
    await file({ target: { files: [{ size: MAX_INPUT + 1, text: async () => base }] } });
    assert.equal(doc.getElementById('report').hidden, true);
  } finally { clearInterval(timer); }
});
