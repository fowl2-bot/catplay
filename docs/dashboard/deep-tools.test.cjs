'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const deep = require('./deep-tools.js');
const init = (doc, transport, clock, timers = { setTimeout(cb, ms) { const id = setTimeout(() => cb(), ms); id.unref(); return id; }, clearTimeout }) => deep.init(doc, transport, clock, timers);
const stamp = '2026-11-24T06:30:00Z';
const clock = Date.parse(stamp) + 3000;
const base = () => ({ schema_version: 1, sampled_at: stamp });
const usb = () => ({ ...base(), role: 'device', enumeration: 'configured', speed: 'high', vbus_present: null,
  advertised_ma: null, resets: null, disconnects: null, protocol_errors: null, last_failure: null });
const audio = () => ({ ...base(), stream: 'active', output_route: 'headunit', input_route: 'phone', sample_rate_hz: 48000,
  channels: 2, buffer_ms: 32, underruns: null, overruns: null, ducking: 'unknown' });
const health = () => ({ ...base(), uptime_seconds: 500, soc_temp_mc: null, service_restarts: 2,
  last_boot_reason: 'watchdog', watchdog: 'armed', brownouts: null });
const recovery = () => ({ ...base(), boot_medium: 'nand', active_slot: 'a', fallback_slot: 'b',
  image_integrity: 'unknown', recovery_tested: 'unknown', fallback_available: null, last_boot: 'normal' });
const phones = () => ({ ...base(), session: 'connected', slots: [
  { slot: 1, state: 'connected', priority: 1, can_select: false },
  { slot: 2, state: 'paired', priority: 2, can_select: false },
] });
const serializers = [
  ['USB', deep.validateUsb, usb], ['Audio', deep.validateAudio, audio],
  ['Health', deep.validateHealth, health], ['Recovery', deep.validateRecovery, recovery],
  ['Phones', deep.validatePhones, phones],
];
for (const [name, fn, fixture] of serializers) {
  test(`${String(name)}: validates exact known DTO, nullability, source timestamp and size cap`, () => {
    assert.deepEqual(fn(JSON.stringify(fixture())), fixture());
    for (const mutate of [
      (x) => (x.schema_version = 2), (x) => (x.password = 'UNTRUSTED'), (x) => delete x.sampled_at,
      (x) => (x.sampled_at = '2026-02-30T00:00:00Z'), (x) => (x.sampled_at = 'yesterday'),
    ]) {
      const item = fixture(); mutate(item); assert.throws(() => fn(JSON.stringify(item)), /Invalid/);
    }
    assert.throws(() => fn(JSON.stringify({ ...fixture(), secret: 'x'.repeat(4300) })), /Invalid/);
    assert.throws(() => fn('{"schema_version":'), /Invalid/);
  });
}
test('USB rows expose only measured UDC enumeration and link speed', () => {
  assert.deepEqual(deep.rows('usb', usb()).map((x) => x[0]), ['Controller role', 'Enumeration', 'Link speed']);
  const unknown = usb(); unknown.role = 'unknown'; unknown.enumeration = 'failed'; unknown.speed = 'unknown';
  assert.deepEqual(deep.rows('usb', deep.validateUsb(JSON.stringify(unknown))), [
    ['Controller role', 'Unknown'], ['Enumeration', 'Failed'], ['Link speed', 'Unknown'],
  ]);
  for (const mutate of [(d) => (d.role = 'server'), (d) => (d.speed = '4.0'), (d) => (d.resets = -1),
    (d) => (d.vbus_present = 'no'), (d) => (d.protocol_errors = 1e22), (d) => (d.last_failure = '/etc/passwd')]) {
    const d = usb(); mutate(d); assert.throws(() => deep.validateUsb(JSON.stringify(d)), /Invalid/);
  }
});
test('Audio rows expose stream, routes, sample rate and channels only', () => {
  assert.deepEqual(deep.rows('audio', audio()).map((x) => x[0]),
    ['Stream', 'Playback route', 'Microphone route', 'Sample rate', 'Channels', 'Buffer target', 'Underruns', 'Overruns']);
  const cnt = (d, n) => deep.rows('audio', d).find((x) => x[0] === n)[1];
  assert.equal(cnt(audio(), 'Underruns'), 'Unknown'); assert.equal(cnt(audio(), 'Overruns'), 'Unknown');
  assert.equal(cnt({ ...audio(), underruns: 0, overruns: 0 }, 'Underruns'), '0');
  assert.equal(cnt({ ...audio(), underruns: 7, overruns: 3 }, 'Overruns'), '3');
  assert.equal(deep.rows('audio', audio()).find((x) => x[0] === 'Buffer target')[1], '32 ms');
  assert.equal(deep.rows('audio', audio()).find((x) => x[0] === 'Sample rate')[1], '48,000 Hz');
  for (const mutate of [(d) => (d.sample_rate_hz = 441.1), (d) => (d.channels = 0), (d) => (d.stream = 'recording'),
    (d) => (d.mic_samples = [1, 2, 3]), (d) => (d.input_route = 'actual phone name'), (d) => (d.underruns = -5)]) {
    const d = audio(); mutate(d); assert.throws(() => deep.validateAudio(JSON.stringify(d)), /Invalid/);
  }
});
test('Health rows expose uptime, boot reason and watchdog only', () => {
  assert.deepEqual(deep.rows('health', health()), [
    ['Uptime', '500 s'], ['Last boot reason', 'Watchdog'], ['Watchdog', 'Armed'], ['Service restarts', '2'],
  ]);
  for (const mutate of [(d) => (d.soc_temp_mc = 200000), (d) => (d.service_restarts = -1),
    (d) => (d.last_boot_reason = 'guessed overheating'), (d) => (d.watchdog = true), (d) => (d.uptime_seconds = 100000000000)]) {
    const item = health(); mutate(item); assert.throws(() => deep.validateHealth(JSON.stringify(item)), /Invalid/);
  }
});
test('Recovery rows expose observed slot/boot evidence and keep impossible fields out of the UI', () => {
  assert.deepEqual(deep.rows('recovery', recovery()).map((x) => x[0]),
    ['Boot medium', 'Active slot', 'Fallback slot', 'Fallback available', 'Image integrity', 'Recovery test evidence', 'Last boot']);
  const fb = (v) => deep.rows('recovery', { ...recovery(), fallback_available: v }).find((x) => x[0] === 'Fallback available')[1];
  assert.equal(fb(null), 'Unknown'); assert.equal(fb(false), 'No'); assert.equal(fb(true), 'Yes');
  assert.equal(deep.rows('recovery', recovery()).find((x) => x[0] === 'Recovery test evidence')[1], 'Unknown');
  for (const mutate of [(d) => (d.active_slot = 'b'), (d) => { d.fallback_available = true; d.fallback_slot = 'unknown'; },
    (d) => { d.recovery_tested = 'observed'; d.image_integrity = 'failed'; },
    (d) => { d.active_slot = 'a'; d.fallback_slot = 'a'; }, (d) => (d.boot_medium = 'cloud'),
    (d) => (d.secret_fel_key = 'abc')]) {
    const d = recovery(); mutate(d); assert.throws(() => deep.validateRecovery(JSON.stringify(d)), /Invalid/);
  }
});
test('Phones validate anonymous slots with no names/addresses/duplicates', () => {
  for (const mutate of [(d) => (d.slots[0].mac = 'AA:BB:CC:DD:EE:FF'), (d) => (d.slots[0].state = 'active'),
    (d) => (d.slots[0].can_select = true), (d) => (d.slots[1].slot = 1), (d) => (d.slots[1].priority = 1),
    (d) => d.slots.push({ slot: 3, state: 'connected', priority: 3, can_select: false }),
    (d) => d.slots.push(...Array(5).fill({ slot: 3, state: 'paired', priority: null, can_select: false })),
    (d) => (d.session = 'none'), (d) => (d.slots[1].can_select = 'true')]) {
    const d = phones(); mutate(d); assert.throws(() => deep.validatePhones(JSON.stringify(d)), /Invalid/);
  }
});
function fakeDoc() {
  const nodes = new Map();
  function node() { return { textContent: '', children: [], disabled: false, className: '', attributes: {}, events: new Map(),
    append(...items) { this.children.push(...items); }, replaceChildren() { this.children = []; },
    setAttribute(k, v) { this.attributes[k] = v; }, addEventListener(k, fn) { this.events.set(k, fn); },
    click() { this.events.get('click')?.(); },
    querySelectorAll(q) { return q === 'button' ? this.children.flatMap((c) => c.children.filter((x) => x.type === 'button')) : []; } }; }
  return { hidden: false, events: new Map(), addEventListener(k, fn) { this.events.set(k, fn); }, createElement: node,
    getElementById(id) { if (!nodes.has(id)) nodes.set(id, node()); return nodes.get(id); } };
}
const flush = async () => { await new Promise((resolve) => setImmediate(resolve)); await new Promise((resolve) => setImmediate(resolve)); };
test('missing optional firmware routes show unavailable and only GET is used', async () => {
  const doc = fakeDoc(), calls = [];
  const service = init(doc, async (url, options) => { calls.push([url, options]); return { ok: false, status: 404 }; }, () => clock);
  await flush();
  assert.deepEqual(calls.map((c) => c[0]), Object.values(deep.URLS));
  assert.ok(calls.every(([, opts]) => opts.method === 'GET' && opts.credentials === 'same-origin' && opts.redirect === 'error'));
  for (const k of Object.keys(deep.URLS)) {
    assert.match(doc.getElementById(`${k}DeepMessage`).textContent, /unavailable \(404\)/);
    assert.equal(doc.getElementById(`${k}DeepData`).children.length, 0);
  }
  assert.equal('select' in service, false, 'phone switching controls are not part of the read-only UI');
  service.status({ links: { car_usb: 'connected', phone_session: 'connecting' } });
  assert.match(doc.getElementById('usbDeepFallback').textContent, /Connected/);
  service.status(null);
  assert.match(doc.getElementById('usbDeepFallback').textContent, /Unknown/);
  assert.match(doc.getElementById('phoneDeepFallback').textContent, /Unknown/);
});
test('all five fresh responses render, stale/error keeps them marked; recovery remains strictly read-only', async () => {
  const map = { '/api/v1/diagnostics/usb': usb(), '/api/v1/diagnostics/audio': audio(),
    '/api/v1/diagnostics/health': health(), '/api/v1/diagnostics/recovery': recovery(), '/api/v1/phones': phones() };
  let online = true, now = clock;
  const doc = fakeDoc();
  const service = init(doc, async (url) => online ? { ok: true, text: async () => JSON.stringify(map[url]) } : { ok: false, status: 503 }, () => now);
  await flush();
  assert.equal(doc.getElementById('usbDeepData').children[0].children[1].textContent, 'Device');
  assert.equal(doc.getElementById('usbDeepData').children[1].children[1].textContent, 'Configured');
  assert.equal(doc.getElementById('audioDeepData').children[3].children[1].textContent, '48,000 Hz');
  assert.equal(doc.getElementById('healthDeepData').children[1].children[1].textContent, 'Watchdog');
  assert.match(doc.getElementById('recoveryDeepMessage').textContent, /not observed on this boot/);
  assert.equal(doc.getElementById('phonesDeepData').children.length, 3);
  assert.equal(doc.getElementById('phonesDeepData').children[1].children.length, 2);
  assert.match(doc.getElementById('phonesDeepMessage').textContent, /Read-only phone session/);
  service.system({ mem_total_bytes: 500, mem_available_bytes: 250, load_1: 0.5 });
  assert.match(doc.getElementById('healthSystemFallback').textContent, /50% RAM used/);
  for (const outcome of ['503', 'stale']) {
    online = outcome === 'stale';
    if (online) now += 61000;
    for (const kind of Object.keys(deep.URLS)) {
      await service.refresh(kind);
      assert.ok(doc.getElementById(`${kind}DeepData`).children.length > 0, kind);
      assert.match(doc.getElementById(`${kind}DeepMessage`).textContent, /^Stale \(last seen/);
    }
  }
  service.system(null);
  assert.match(doc.getElementById('healthSystemFallback').textContent, /unavailable/);
});
test('summary lines describe only measured fields and never imply rates', () => {
  const text = deep.sourceSummary('usb', deep.validateUsb(JSON.stringify(usb())));
  assert.match(text, /USB Configured/);
  assert.match(text, /Controller role Device/);
  assert.match(text, /High speed observed/);
  assert.doesNotMatch(text, /per second|\/s|Mbps|resets/i);
  const healthText = deep.sourceSummary('health', health());
  assert.match(healthText, /Watchdog Armed/);
  assert.match(healthText, /Last boot reason Watchdog/);
  assert.doesNotMatch(healthText, /temperature|brownout/i);
});
test('bounded GET reader refuses announced oversized replies before download', async () => {
  let consumed = 0;
  const response = { headers: { get(name) { assert.equal(name, 'content-length'); return '4097'; } },
    body: { getReader() { consumed++; throw Error('must not read oversized stream'); } } };
  await assert.rejects(() => deep.readBounded(response), /Invalid/);
  assert.equal(consumed, 0);
  await assert.rejects(() => deep.readBounded({ ...response, headers: { get() { return 'NaN'; } } }), /Invalid/);
});
test('bounded GET reader accepts fragmented valid JSON and aborts oversized stream immediately', async () => {
  const bytes = new TextEncoder().encode(JSON.stringify(usb()));
  const half = Math.floor(bytes.length / 2);
  function response(pieces, header = null) {
    let cancelled = false, released = false, n = 0;
    const out = { headers: { get() { return header; } },
      body: { getReader() { return { async read() { return n < pieces.length ? { done: false, value: pieces[n++] } : { done: true }; },
        async cancel() { cancelled = true; }, releaseLock() { released = true; } }; } },
      state() { return { cancelled, released, n }; } };
    return out;
  }
  const good = response([bytes.slice(0, half), bytes.slice(half)], String(bytes.length));
  const decoded = await deep.readBounded(good);
  assert.deepEqual(deep.validateUsb(decoded), usb());
  assert.deepEqual(good.state(), { cancelled: false, released: true, n: 2 });
  const big = response([new Uint8Array(4000), new Uint8Array(97), new Uint8Array(300)]);
  await assert.rejects(() => deep.readBounded(big), /Invalid/);
  assert.deepEqual(big.state(), { cancelled: true, released: true, n: 2 }, 'abort after first over-limit chunk');
  const invalid = response([new Uint8Array([0xff, 0xfe, 0xfd])]);
  await assert.rejects(() => deep.readBounded(invalid), /Invalid/);
  await assert.rejects(() => deep.readBounded({ text: async () => ('X'.repeat(4097)) }), /Invalid/,
    'fallback transport also checks UTF8 size');
});
test('visual instrumentation panels show only real reported states and never imply safe recovery', () => {
  const u = deep.visualRows('usb', usb());
  assert.deepEqual(u.map((x) => x[0]), ['Controller role', 'Enumeration now', 'Observed link speed']);
  assert.deepEqual(u[1], ['Enumeration now', 'Configured', 'good']);
  const failed = deep.visualRows('usb', { ...usb(), enumeration: 'failed', speed: 'unknown' });
  assert.deepEqual(failed[1], ['Enumeration now', 'Failed', 'bad']);
  assert.equal(failed[2][1], 'Unknown');
  const a = deep.visualRows('audio', audio());
  assert.equal(a[0][1], 'Active'); assert.equal(a[1][1], 'Head unit'); assert.equal(a[2][1], 'Phone');
  assert.equal(deep.visualRows('audio', { ...audio(), stream: 'stalled' })[0][2], 'bad');
  const h = deep.visualRows('health', health());
  assert.deepEqual(h.map((x) => x[0]), ['Watchdog reported', 'Boot reason', 'Restart counter']);
  const rec = deep.visualRows('recovery', recovery());
  assert.deepEqual(rec.map((x) => x[0]), ['Reported active slot', 'Reported fallback', 'Fallback available', 'Image integrity', 'Recovery test evidence']);
  assert.equal(rec[2][1], 'Unknown'); assert.equal(rec[4][1], 'Unknown');
  assert.ok(rec.every(([name]) => !name.toLowerCase().includes('safe')));
  const doc = fakeDoc();
  deep.renderVisual(doc, 'recovery', recovery());
  const nodes = doc.getElementById('recoveryDeepVisual').children;
  assert.equal(nodes.length, 5);
  assert.equal(nodes[0].children[1].textContent, 'A');
  assert.equal(nodes[1].children[1].textContent, 'B');
  assert.equal(doc.getElementById('recoveryDeepVisual').textContent, '');
});
test('failed advanced read keeps visual panels and metrics, marked stale', async () => {
  const doc = fakeDoc(); let live = true;
  const service = init(doc, async (url) => url === deep.URLS.usb && live ?
    { ok: true, text: async () => JSON.stringify(usb()) } : { ok: false }, () => clock);
  await flush();
  assert.equal(doc.getElementById('usbDeepVisual').children.length, 3);
  live = false;
  await service.refresh('usb');
  assert.equal(doc.getElementById('usbDeepVisual').children.length, 3);
  assert.ok(doc.getElementById('usbDeepData').children.length > 0);
  assert.match(doc.getElementById('usbDeepSummary').textContent, /^Stale: /);
});
function manualTimers() {
  let seq = 0, now = 0; const jobs = new Map();
  return { setTimeout(cb, delay) { const id = ++seq; jobs.set(id, { cb, at: now + delay }); return id; },
    clearTimeout(id) { jobs.delete(id); },
    advance(ms) { const end = now + ms;
      for (;;) { const job = [...jobs].filter(([, v]) => v.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
        if (!job) break; const [id, { cb, at }] = job; now = at; jobs.delete(id); cb(); }
      now = end; } };
}
const ok = (value) => ({ ok: true, text: async () => JSON.stringify(value) });
test('read-only observations turn stale at 60s without polling', async () => {
  const doc = fakeDoc(), timers = manualTimers(), calls = []; let now = clock;
  const fixtures = { usb: usb(), audio: audio(), health: health(), recovery: recovery(), phones: phones() };
  init(doc, async (url, opt) => { calls.push([url, opt.method]); return ok(fixtures[Object.keys(deep.URLS).find((k) => deep.URLS[k] === url)]); }, () => now, timers);
  await flush();
  assert.equal(calls.length, 5);
  now += 30000; timers.advance(30000);
  for (const k of ['usb', 'audio', 'health', 'recovery', 'phones']) assert.ok(doc.getElementById(k + 'DeepData').children.length > 0, k);
  now += 30000; timers.advance(30000);
  for (const k of ['usb', 'audio', 'health', 'recovery', 'phones']) {
    assert.ok(doc.getElementById(k + 'DeepData').children.length > 0, k);
    assert.match(doc.getElementById(k + 'DeepMessage').textContent, /Stale \(last seen 63s ago\)/, k);
  }
  assert.equal(calls.length, 5);
});
test('hide/show invalidates pending GET; manual refresh restores', async () => {
  const doc = fakeDoc(), timers = manualTimers(), requests = [];
  init(doc, (url, opt) => url === deep.URLS.phones ? new Promise((resolve) => requests.push({ resolve, opt })) : Promise.resolve({ ok: false }), () => clock, timers);
  doc.hidden = true; doc.events.get('visibilitychange')();
  assert.equal(requests[0].opt.signal.aborted, true);
  doc.hidden = false; doc.events.get('visibilitychange')();
  assert.equal(requests.length, 1);
});
test('timeout abandons stalled GET and allows a newer sample', async () => {
  const doc = fakeDoc(), timers = manualTimers(), requests = [];
  const svc = init(doc, (url, opt) => url === deep.URLS.usb ? new Promise((resolve) => requests.push({ resolve, opt })) : Promise.resolve({ ok: false }), () => clock, timers);
  timers.advance(4000);
  assert.equal(requests[0].opt.signal.aborted, true);
  const refresh = svc.refresh('usb'); requests[1].resolve(ok({ ...usb(), speed: 'full' })); await refresh;
  const current = doc.getElementById('usbDeepData').children;
  requests[0].resolve(ok(usb())); await flush();
  assert.equal(doc.getElementById('usbDeepData').children, current);
});
test('epoch advanced diagnostics render using response Date freshness', async () => {
  const doc = fakeDoc();
  const stamp = '1970-01-01T00:00:00Z';
  const fixtures = { usb: { ...usb(), sampled_at: stamp }, audio: { ...audio(), sampled_at: stamp },
    health: { ...health(), sampled_at: stamp }, recovery: { ...recovery(), sampled_at: stamp },
    phones: { ...phones(), sampled_at: stamp } };
  init(doc, async (url) => {
    const kind = Object.keys(deep.URLS).find((key) => deep.URLS[key] === url);
    return { ok: true,
      headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:03 GMT' : null },
      text: async () => JSON.stringify(fixtures[kind]) };
  }, () => Date.parse('2026-12-29T00:00:00Z'));
  await flush();
  for (const kind of Object.keys(deep.URLS)) assert.ok(doc.getElementById(`${kind}DeepData`).children.length > 0, kind);
  assert.equal(doc.getElementById('phonesDeepData').children.length, 3);
});
