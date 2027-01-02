'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const shared = require('./device-response.js');
const btMetrics = require('./bt-metrics.js');

class Element {
  constructor(tag = 'div') {
    this.tagName = tag;
    this.children = [];
    this.textContent = '';
    this.className = '';
    this.attributes = {};
    this.events = new Map();
    this.hidden = false;
  }
  append(...children) { this.children.push(...children); }
  replaceChildren() { this.children = []; }
  setAttribute(name, value) { this.attributes[name] = value; }
  removeAttribute(name) { delete this.attributes[name]; }
  addEventListener(name, cb) { this.events.set(name, cb); }
  click() { this.events.get('click')?.(); }
  set innerHTML(_) { throw new Error('Unsafe HTML assignment'); }
}
function document() {
  const nodes = new Map();
  const events = new Map();
  return {
    hidden: false,
    createElement: (tag) => new Element(tag),
    getElementById: (id) => {
      if (!nodes.has(id)) nodes.set(id, new Element());
      return nodes.get(id);
    },
    addEventListener: (name, cb) => events.set(name, cb),
    events,
  };
}
function timers() {
  let next = 0;
  return {
    setTimeout: () => ++next,
    clearTimeout: () => {},
    setInterval: () => ++next,
    clearInterval: () => {},
  };
}
const latency = (count = 3, min = 80, max = 160, average = 120, last = 160) => ({
  count, min_ms: min, max_ms: max, sum_ms: count === 0 ? 0 : Math.round(average * count),
  average_ms: average, last_ms: last,
});
const emptyLatency = () => ({
  count: 0, min_ms: null, max_ms: null, sum_ms: 0, average_ms: null, last_ms: null,
});
const backend = (name, offset = 0) => ({
  backend: name,
  connect_attempts: 3 + offset,
  connect_successes: 2 + offset,
  connect_failures: 1,
  reconnect_attempts: 1 + offset,
  reconnect_successes: 1 + offset,
  reconnect_failures: 0,
  pairing_attempts: 2 + offset,
  pairing_successes: 2 + offset,
  pairing_failures: 0,
  unexpected_drops: offset,
  connect_latency_ms: offset ? latency() : emptyLatency(),
  time_to_carplay_ms: offset ? latency(2, 100, 200, 150, 200) : latency(1, 50, 50, 50, 50),
  pairing_latency_ms: latency(1, 40, 40, 40, 40),
});
const snapshot = () => ({
  schema_version: 1,
  sampled_at: new Date().toISOString(),
  backends: [backend('bluez', 0), backend('kernel', 1)],
});
const response = (value, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => null },
  text: async () => typeof value === 'string' ? value : JSON.stringify(value),
});
const flush = async () => {
  await new Promise((resolve) => setImmediate(resolve));
  await new Promise((resolve) => setImmediate(resolve));
};
function allText(node, out = []) {
  if (node.textContent) out.push(node.textContent);
  for (const child of node.children || []) allText(child, out);
  return out;
}
function findRow(table, label) {
  const tbody = table.children[1];
  return tbody.children.find((row) => row.children[0].textContent === label);
}

test('strict BT metrics DTO accepts both backends and rejects malformed payloads', () => {
  const d = snapshot();
  assert.deepEqual(btMetrics.validate(JSON.stringify(d)), d);
  const cases = [
    (x) => { x.schema_version = 2; },
    (x) => { x.mac = 'SECRET'; },
    (x) => { delete x.backends; },
    (x) => { x.backends = [x.backends[0]]; },
    (x) => { x.backends[1].backend = 'bluez'; },
    (x) => { x.backends.reverse(); },
    (x) => { x.backends[0].backend = 'hci0'; },
    (x) => { x.backends[0].connect_attempts = -1; },
    (x) => { x.backends[0].connect_attempts = true; },
    (x) => { x.backends[0].connect_attempts = 1.5; },
    (x) => { x.backends[0].extra = 'SECRET'; },
    (x) => { delete x.backends[0].unexpected_drops; },
    (x) => { x.backends[0].connect_latency_ms.min_ms = 0; },
    (x) => { x.backends[0].pairing_latency_ms = latency(1, 40, 40, 40, 41); },
    (x) => { x.backends[0].time_to_carplay_ms.average_ms = -1; },
    (x) => { x.backends[0].time_to_carplay_ms.average_ms = 1e309; },
    (x) => { delete x.backends[0].pairing_latency_ms.count; },
    (x) => { x.sampled_at = '2026-02-30T00:00:00Z'; },
  ];
  for (const mutate of cases) {
    const value = snapshot();
    mutate(value);
    assert.throws(() => btMetrics.validate(JSON.stringify(value)), /Invalid/);
  }
  assert.throws(() => btMetrics.validate('x'.repeat(btMetrics.MAX_RESPONSE + 1)), /Invalid/);
  assert.throws(() => btMetrics.validate('{'), /Invalid/);
});

test('render builds a side-by-side bluez vs kernel numeric table with escaped text', () => {
  const doc = document();
  const d = snapshot();
  btMetrics.render(d, doc);
  const area = doc.getElementById('btMetrics');
  assert.equal(area.children.length, 1);
  const table = area.children[0];
  assert.equal(table.tagName, 'table');
  const header = table.children[0].children[0].children.map((cell) => cell.textContent);
  assert.deepEqual(header, ['Metric', 'bluez', 'kernel']);
  assert.deepEqual(findRow(table, 'Connect attempts').children.map((c) => c.textContent), ['Connect attempts', '3', '4']);
  assert.deepEqual(findRow(table, 'Reconnect successes').children.map((c) => c.textContent), ['Reconnect successes', '1', '2']);
  assert.deepEqual(findRow(table, 'Pairing failures').children.map((c) => c.textContent), ['Pairing failures', '0', '0']);
  assert.deepEqual(findRow(table, 'Unexpected drops').children.map((c) => c.textContent), ['Unexpected drops', '0', '1']);
  assert.deepEqual(findRow(table, 'Connect latency min (ms)').children.map((c) => c.textContent), ['Connect latency min (ms)', 'Unknown', '80']);
  assert.deepEqual(findRow(table, 'Connect latency avg (ms)').children.map((c) => c.textContent), ['Connect latency avg (ms)', 'Unknown', '120']);
  assert.deepEqual(findRow(table, 'Time to CarPlay latency max (ms)').children.map((c) => c.textContent), ['Time to CarPlay latency max (ms)', '50', '200']);
  assert.equal(area.children.some((node) => node.tagName === 'img' || node.tagName === 'script'), false);
});

test('polling uses same-origin no-store GET and renders values through textContent', async () => {
  shared.forget();
  const doc = document();
  const calls = [];
  const session = btMetrics.init(doc, async (url, options) => {
    calls.push([url, options]);
    return response(snapshot());
  }, timers());
  await flush();
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], '/api/v1/diagnostics/bt-metrics');
  assert.equal(calls[0][1].method, 'GET');
  assert.equal(calls[0][1].cache, 'no-store');
  assert.equal(calls[0][1].credentials, 'same-origin');
  assert.equal(calls[0][1].redirect, 'error');
  assert.equal(doc.getElementById('btMetrics').children.length, 1);
  assert.match(doc.getElementById('btMetricsMessage').textContent, /Bluetooth metrics live/);
  assert.ok(shared.retained('bt_metrics') !== null);
  session.stop();
  shared.forget();
});

test('503 clears to a calm unavailable state and forgets retained state', async () => {
  shared.forget();
  const doc = document();
  let mode = 'active';
  const session = btMetrics.init(doc, async () => {
    if (mode === 'active') return response(snapshot());
    return { ok: false, status: 503, text: async () => { throw new Error('error body must not be read'); } };
  }, timers());
  await flush();
  assert.equal(doc.getElementById('btMetrics').children.length, 1);
  mode = '503';
  await session.refresh();
  assert.equal(doc.getElementById('btMetrics').children.length, 0);
  assert.equal(doc.getElementById('btMetricsMessage').textContent, 'Bluetooth metrics unavailable.');
  assert.doesNotMatch(doc.getElementById('btMetricsMessage').textContent, /error|exception|fatal/i);
  assert.equal(shared.retained('bt_metrics'), null);
  session.stop();
});

test('403 evicts the panel, retained observation and only that route key', async () => {
  shared.forget();
  shared.remember('system', '{"schema_version":1}', 1000, 1000, 1000);
  const doc = document();
  let denied = false;
  const session = btMetrics.init(doc, async () => {
    if (denied) return { ok: false, status: 403, text: async () => { throw new Error('must not read 403 body'); } };
    return response(snapshot());
  }, timers());
  await flush();
  assert.equal(doc.getElementById('btMetrics').children.length, 1);
  assert.ok(shared.retained('bt_metrics') !== null);
  denied = true;
  await session.refresh();
  assert.equal(doc.getElementById('btMetrics').children.length, 0);
  assert.match(doc.getElementById('btMetricsMessage').textContent, /403/);
  assert.match(doc.getElementById('btMetricsMessage').textContent, /denied this request/);
  assert.equal(shared.retained('bt_metrics'), null);
  assert.ok(shared.retained('system') !== null, '403 must evict only the refused route');
  session.stop();
  shared.forget();
});

test('bounded reading rejects oversized content length, streamed bodies and invalid UTF-8', async () => {
  await assert.rejects(() => btMetrics.readBounded({
    headers: { get: () => String(btMetrics.MAX_RESPONSE + 1) },
    text: async () => '{}',
  }), /Invalid/);
  await assert.rejects(() => btMetrics.readBounded({
    headers: { get: () => null },
    text: async () => 'x'.repeat(btMetrics.MAX_RESPONSE + 1),
  }), /Invalid/);
  const oversized = {
    headers: { get: () => null },
    body: {
      getReader: () => ({
        read: async () => ({ done: false, value: new Uint8Array(btMetrics.MAX_RESPONSE + 1) }),
        cancel: async () => {},
        releaseLock: () => {},
      }),
    },
  };
  await assert.rejects(() => btMetrics.readBounded(oversized), /Invalid/);
  const invalidUtf8 = {
    headers: { get: () => null },
    body: {
      getReader: () => ({
        read: async () => ({ done: false, value: new Uint8Array([0xff]) }),
        cancel: async () => {},
        releaseLock: () => {},
      }),
    },
  };
  await assert.rejects(() => btMetrics.readBounded(invalidUtf8), /Invalid/);
});

test('panel script uses fixed endpoint and safe DOM without storage or logging', () => {
  const source = fs.readFileSync(path.join(__dirname, 'bt-metrics.js'), 'utf8');
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  const entry = fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8');
  const admin = fs.readFileSync(path.join(__dirname, 'admin.js'), 'utf8');
  assert.ok(entry.includes('./bt-metrics.js'));
  assert.match(html, /id="btMetrics"/);
  assert.match(html, /id="btMetricsMessage"/);
  assert.match(html, /id="reloadBtMetrics"/);
  assert.match(admin, /'reloadBtMetrics'/);
  assert.match(source, /\/api\/v1\/diagnostics\/bt-metrics/);
  assert.match(source, /cache: 'no-store'/);
  assert.match(source, /credentials: 'same-origin'/);
  assert.doesNotMatch(source, /\.innerHTML\s*=|\beval\s*\(|\blocalStorage\b|\bsessionStorage\b|\bindexedDB\b|document\.cookie|\bconsole\s*\.|method:\s*'PUT'|method:\s*'POST'/);
});
