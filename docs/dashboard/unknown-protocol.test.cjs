'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const shared = require('./device-response.js');
const unknownProtocol = require('./unknown-protocol.js');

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
const entry = (overrides = {}) => ({
  channel: 'iap2', kind: 'message_id', key: '0x1234', count: 3, ...overrides,
});
const captureEntry = (overrides = {}) => ({
  channel: 'iap2', kind: 'message_id', key: '0x5678', count: 1,
  redacted: false, byte_len: 4, hex: 'deadbeef', truncated: false, ...overrides,
});
const capture = (overrides = {}) => ({
  schema_version: 1,
  enabled: true,
  entries: [captureEntry(), captureEntry({
    channel: 'airplay', kind: 'command', key: 'passphrase', count: 2,
    redacted: true, byte_len: 12, hex: null,
  })],
  dropped_bytes: 0,
  dropped_entries: 0,
  truncated: false,
  ...overrides,
});
const snapshot = () => ({
  schema_version: 1,
  sampled_at: new Date().toISOString(),
  entries: [entry()],
  dropped_distinct: 2,
  total_observations: 7,
});
const withCapture = () => ({ ...snapshot(), capture: capture() });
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
function findTag(node, tag, out = []) {
  if (node.tagName === tag) out.push(node);
  for (const child of node.children || []) findTag(child, tag, out);
  return out;
}

test('strict unknown-protocol DTO accepts omitted or present capture and rejects malformed payloads', () => {
  const omitted = snapshot();
  assert.deepEqual(unknownProtocol.validate(JSON.stringify(omitted)), omitted);
  assert.equal(Object.hasOwn(unknownProtocol.validate(JSON.stringify(omitted)), 'capture'), false);
  const present = withCapture();
  assert.deepEqual(unknownProtocol.validate(JSON.stringify(present)), present);
  assert.deepEqual(unknownProtocol.validate(JSON.stringify({
    ...snapshot(), capture: capture({ enabled: false, entries: [], dropped_bytes: 0, dropped_entries: 0, truncated: false }),
  })), {
    ...snapshot(),
    capture: capture({ enabled: false, entries: [], dropped_bytes: 0, dropped_entries: 0, truncated: false }),
  });
  const cases = [
    (x) => { x.schema_version = 2; },
    (x) => { x.payload = 'SECRET'; },
    (x) => { delete x.dropped_distinct; },
    (x) => { x.entries = [{ channel: 'ia p2', kind: 'message_id', key: '0x1234', count: 1 }]; },
    (x) => { x.entries = [{ channel: 'iap2', kind: 'message.id', key: '0x1234', count: 1 }]; },
    (x) => { x.entries = [{ channel: 'iap2', kind: 'message_id', key: 'has space', count: 1 }]; },
    (x) => { x.entries = [{ channel: 'iap2', kind: 'message_id', key: 'A'.repeat(49), count: 1 }]; },
    (x) => { x.entries = [{ channel: 'iap2', kind: 'message_id', key: '0x1234', count: -1 }]; },
    (x) => { x.entries = [{ channel: 'iap2', kind: 'message_id', key: '0x1234', count: true }]; },
    (x) => { x.entries = [{ channel: 'iap2', kind: 'message_id', key: '0x1234' }]; },
    (x) => { x.entries = Array.from({ length: 65 }, (_, i) => entry({ key: `k${i}` })); },
    (x) => { x.capture = null; },
    (x) => { x.capture = capture({ schema_version: 2 }); },
    (x) => { x.capture = capture({ enabled: 'true' }); },
    (x) => { x.capture = capture({ entries: [captureEntry({ hex: 'DEADBEEF' })] }); },
    (x) => { x.capture = capture({ entries: [captureEntry({ hex: 'abc' })] }); },
    (x) => { x.capture = capture({ entries: [captureEntry({ hex: 'ab'.repeat(1025) })] }); },
    (x) => { x.capture = capture({ entries: [captureEntry({ hex: 'abcd', byte_len: 1 })] }); },
    (x) => { x.capture = capture({ entries: [captureEntry({ redacted: true, hex: 'abcd' })] }); },
    (x) => { x.capture = capture({ entries: [{ ...captureEntry(), hex: undefined }] }); },
    (x) => { x.capture = capture({ enabled: false }); },
    (x) => { x.capture = capture({ truncated: 'false' }); },
    (x) => { x.capture = capture({ entries: Array.from({ length: 65 }, () => captureEntry()) }); },
    (x) => { x.sampled_at = '2026-02-30T00:00:00Z'; },
  ];
  for (const mutate of cases) {
    const value = withCapture();
    mutate(value);
    assert.throws(() => unknownProtocol.validate(JSON.stringify(value)), /Invalid/);
  }
  assert.throws(() => unknownProtocol.validate('x'.repeat(unknownProtocol.MAX_RESPONSE + 1)), /Invalid/);
  assert.throws(() => unknownProtocol.validate('{'), /Invalid/);
});

test('render shows bounded metadata table and omits details when capture is omitted', () => {
  const doc = document();
  const d = snapshot();
  unknownProtocol.render(d, doc);
  const area = doc.getElementById('unknownProtocol');
  assert.equal(findTag(area, 'details').length, 0);
  const text = allText(area).join(' | ');
  assert.match(text, /dropped_distinct: 2/);
  assert.match(text, /total_observations: 7/);
  const table = findTag(area, 'table')[0];
  const row = table.children[1].children[0];
  assert.deepEqual(row.children.map((cell) => cell.textContent), ['iap2', 'message_id', '0x1234', '3']);
  assert.equal(allText(area).join(' ').includes('capture'), false);
});

test('render shows present capture in a collapsed details section with text-only hex fields', () => {
  const doc = document();
  const d = withCapture();
  unknownProtocol.render(d, doc);
  const area = doc.getElementById('unknownProtocol');
  const details = findTag(area, 'details');
  assert.equal(details.length, 1);
  assert.notEqual(details[0].open, true, 'details must start collapsed');
  const text = allText(details[0]).join(' | ');
  assert.match(text, /dropped_bytes: 0/);
  assert.match(text, /dropped_entries: 0/);
  assert.match(text, /truncated: false/);
  assert.match(text, /deadbeef/);
  assert.match(text, /Redacted/);
  assert.match(text, /byte_len/);
  assert.match(text, /redacted/);
  const rows = findTag(details[0], 'tbody')[0].children;
  assert.equal(rows.length, 2);
  assert.deepEqual(rows[0].children.map((cell) => cell.textContent),
    ['iap2', 'message_id', '0x5678', '1', 'false', '4', 'deadbeef', 'false']);
  assert.deepEqual(rows[1].children.map((cell) => cell.textContent),
    ['airplay', 'command', 'passphrase', '2', 'true', '12', 'Redacted', 'false']);

  const truncated = { ...snapshot(), capture: capture({ dropped_bytes: 9, dropped_entries: 1, truncated: true }) };
  unknownProtocol.render(truncated, doc);
  const truncatedText = allText(doc.getElementById('unknownProtocol')).join(' | ');
  assert.match(truncatedText, /dropped_bytes: 9/);
  assert.match(truncatedText, /truncated: true/);
});

test('render escapes hostile strings strictly through textContent', () => {
  const doc = document();
  const hostile = {
    schema_version: 1,
    sampled_at: new Date().toISOString(),
    entries: [{
      channel: '<img src=x onerror="window.__pwned=1">',
      kind: '<script>window.__pwned=2</script>',
      key: '"><b>bold</b>',
      count: 1,
    }],
    dropped_distinct: 1,
    total_observations: 1,
    capture: capture({
      entries: [captureEntry({
        channel: '<svg onload=window.__pwned=3>',
        kind: 'command',
        key: 'passphrase',
        hex: '<iframe src=javascript:alert(1)>',
        byte_len: 30,
      })],
    }),
  };
  unknownProtocol.render(hostile, doc);
  const area = doc.getElementById('unknownProtocol');
  const tags = [];
  const walk = (node) => {
    if (node.tagName) tags.push(node.tagName);
    for (const child of node.children || []) walk(child);
  };
  walk(area);
  assert.equal(tags.some((tag) => ['img', 'script', 'b', 'svg', 'iframe'].includes(tag)), false);
  const text = allText(area).join(' | ');
  assert.ok(text.includes(hostile.entries[0].channel));
  assert.ok(text.includes(hostile.entries[0].kind));
  assert.ok(text.includes(hostile.entries[0].key));
  assert.ok(text.includes(hostile.capture.entries[0].hex));
});

test('polling uses same-origin no-store GET and renders active omitted capture', async () => {
  shared.forget();
  const doc = document();
  const calls = [];
  const session = unknownProtocol.init(doc, async (url, options) => {
    calls.push([url, options]);
    return response(snapshot());
  }, timers());
  await flush();
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], '/api/v1/diagnostics/unknown-protocol');
  assert.equal(calls[0][1].method, 'GET');
  assert.equal(calls[0][1].cache, 'no-store');
  assert.equal(calls[0][1].credentials, 'same-origin');
  assert.equal(calls[0][1].redirect, 'error');
  assert.equal(findTag(doc.getElementById('unknownProtocol'), 'table').length, 1);
  assert.equal(findTag(doc.getElementById('unknownProtocol'), 'details').length, 0);
  assert.match(doc.getElementById('unknownProtocolMessage').textContent, /Unknown-protocol observations live/);
  assert.ok(shared.retained('unknown_protocol') !== null);
  session.stop();
  shared.forget();
});

test('init renders present capture in collapsed details', async () => {
  shared.forget();
  const doc = document();
  const session = unknownProtocol.init(doc, async () => response(withCapture()), timers());
  await flush();
  const details = findTag(doc.getElementById('unknownProtocol'), 'details');
  assert.equal(details.length, 1);
  assert.notEqual(details[0].open, true);
  assert.match(allText(details[0]).join(' '), /deadbeef/);
  session.stop();
  shared.forget();
});

test('503 clears to a calm unavailable state and forgets retained state', async () => {
  shared.forget();
  const doc = document();
  let mode = 'active';
  const session = unknownProtocol.init(doc, async () => {
    if (mode === 'active') return response(snapshot());
    return { ok: false, status: 503, text: async () => { throw new Error('error body must not be read'); } };
  }, timers());
  await flush();
  assert.ok(doc.getElementById('unknownProtocol').children.length > 0);
  mode = '503';
  await session.refresh();
  assert.equal(doc.getElementById('unknownProtocol').children.length, 0);
  assert.equal(doc.getElementById('unknownProtocolMessage').textContent, 'Unknown-protocol diagnostics unavailable.');
  assert.doesNotMatch(doc.getElementById('unknownProtocolMessage').textContent, /error|exception|fatal/i);
  assert.equal(shared.retained('unknown_protocol'), null);
  session.stop();
});

test('403 evicts the panel, retained observation and only that route key', async () => {
  shared.forget();
  shared.remember('system', '{"schema_version":1}', 1000, 1000, 1000);
  const doc = document();
  let denied = false;
  const session = unknownProtocol.init(doc, async () => {
    if (denied) return { ok: false, status: 403, text: async () => { throw new Error('must not read 403 body'); } };
    return response(withCapture());
  }, timers());
  await flush();
  assert.ok(findTag(doc.getElementById('unknownProtocol'), 'details').length === 1);
  assert.ok(shared.retained('unknown_protocol') !== null);
  denied = true;
  await session.refresh();
  assert.equal(doc.getElementById('unknownProtocol').children.length, 0);
  assert.match(doc.getElementById('unknownProtocolMessage').textContent, /403/);
  assert.match(doc.getElementById('unknownProtocolMessage').textContent, /denied this request/);
  assert.equal(shared.retained('unknown_protocol'), null);
  assert.ok(shared.retained('system') !== null, '403 must evict only the refused route');
  session.stop();
  shared.forget();
});

test('bounded reading rejects oversized responses and invalid UTF-8', async () => {
  await assert.rejects(() => unknownProtocol.readBounded({
    headers: { get: () => String(unknownProtocol.MAX_RESPONSE + 1) },
    text: async () => '{}',
  }), /Invalid/);
  await assert.rejects(() => unknownProtocol.readBounded({
    headers: { get: () => null },
    text: async () => 'x'.repeat(unknownProtocol.MAX_RESPONSE + 1),
  }), /Invalid/);
  await assert.rejects(() => unknownProtocol.readBounded({
    headers: { get: () => null },
    body: {
      getReader: () => ({
        read: async () => ({ done: false, value: new Uint8Array([0xff]) }),
        cancel: async () => {},
        releaseLock: () => {},
      }),
    },
  }), /Invalid/);
});

test('panel script uses fixed endpoint and safe DOM without storage or logging', () => {
  const source = fs.readFileSync(path.join(__dirname, 'unknown-protocol.js'), 'utf8');
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  const entry = fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8');
  const admin = fs.readFileSync(path.join(__dirname, 'admin.js'), 'utf8');
  assert.ok(entry.includes('./unknown-protocol.js'));
  assert.match(html, /id="unknownProtocol"/);
  assert.match(html, /id="unknownProtocolMessage"/);
  assert.match(html, /id="reloadUnknownProtocol"/);
  assert.match(admin, /'reloadUnknownProtocol'/);
  assert.match(source, /\/api\/v1\/diagnostics\/unknown-protocol/);
  assert.match(source, /cache: 'no-store'/);
  assert.match(source, /credentials: 'same-origin'/);
  assert.doesNotMatch(source, /innerHTML|\beval\s*\(|\blocalStorage\b|\bsessionStorage\b|\bindexedDB\b|document\.cookie|\bconsole\s*\.|method:\s*'PUT'|method:\s*'POST'/);
});

test('re-rendering keeps an opened capture section open and starts collapsed', () => {
  const doc = document();
  const area = doc.getElementById('unknownProtocol');
  unknownProtocol.render(withCapture(), doc);
  const [first] = findTag(area, 'details');
  assert.equal(first.open, false);
  first.open = true;
  unknownProtocol.render(withCapture(), doc);
  const [second] = findTag(area, 'details');
  assert.notEqual(second, first);
  assert.equal(second.open, true);
});
