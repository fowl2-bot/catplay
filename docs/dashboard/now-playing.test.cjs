'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const shared = require('./device-response.js');
const nowPlaying = require('./now-playing.js');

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
const active = () => ({
  available: true,
  title: 'Night Drive',
  artist: 'Band Name',
  album: 'Album',
  duration_ms: 180000,
  elapsed_ms: 42000,
  playback_status: 'playing',
  source: 'iap2',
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

test('strict now-playing DTO accepts bounded active/empty summaries and rejects extras', () => {
  assert.deepEqual(nowPlaying.validate(JSON.stringify(active())), active());
  assert.deepEqual(nowPlaying.validate('{"available":false}'), { available: false });
  const nulls = {
    available: true, title: null, artist: null, album: null,
    duration_ms: null, elapsed_ms: null, playback_status: 'unknown', source: 'iap2',
  };
  assert.deepEqual(nowPlaying.validate(JSON.stringify(nulls)), nulls);
  const cases = [
    (d) => { d.extra = 'SECRET'; },
    (d) => { delete d.album; },
    (d) => { d.available = false; },
    (d) => { d.playback_status = 'buffering'; },
    (d) => { d.source = 'airplay'; },
    (d) => { d.title = 3; },
    (d) => { d.title = ' Night Drive'; },
    (d) => { d.title = 'Night\nDrive'; },
    (d) => { d.title = 'Night\u202eDrive'; },
    (d) => { d.title = 'A'.repeat(257); },
    (d) => { d.duration_ms = -1; },
    (d) => { d.elapsed_ms = 1.5; },
    (d) => { d.elapsed_ms = true; },
    (d) => { d.duration_ms = 0x100000000; },
  ];
  for (const mutate of cases) {
    const value = active();
    mutate(value);
    assert.throws(() => nowPlaying.validate(JSON.stringify(value)), /Invalid/);
  }
  assert.throws(() => nowPlaying.validate('{"available":false,"title":"x"}'), /Invalid/);
  assert.throws(() => nowPlaying.validate('{"error":"unavailable"}'), /Invalid/);
  assert.throws(() => nowPlaying.validate('{'), /Invalid/);
  assert.throws(() => nowPlaying.validate('x'.repeat(2049)), /Invalid/);
});

test('active track renders every media field as escaped text with progress', () => {
  shared.forget();
  const doc = document();
  const tricky = {
    ...active(),
    title: '<img src=x onerror="window.__pwned=1">Tom & Jerry',
    artist: '<b>Artist</b>',
    album: 'Album "quoted" & <script>',
  };
  nowPlaying.render(tricky, doc);
  const area = doc.getElementById('nowPlaying');
  assert.equal(area.children.length, 1);
  const track = area.children[0];
  const head = track.children[0], meta = track.children[1];
  assert.equal(head.children[0].textContent, tricky.title);
  assert.equal(head.children[1].textContent, 'playing');
  assert.equal(meta.children[0].textContent, tricky.artist);
  assert.equal(meta.children[1].textContent, tricky.album);
  const bar = track.children[2];
  assert.equal(bar.tagName, 'progress');
  assert.equal(bar.max, 100);
  assert.ok(Math.abs(bar.value - (42000 / 180000) * 100) < 1e-9);
  assert.equal(bar.attributes['aria-valuetext'], '0:42 / 3:00');
  assert.equal(track.children[3].textContent, '0:42 / 3:00');
  assert.equal(area.children.some((node) => node.tagName === 'img' || node.tagName === 'script'), false);
});

test('progress formatting handles missing and zero duration, missing elapsed and overflow', () => {
  assert.deepEqual(nowPlaying.formatProgress(42000, 180000), {
    percent: (42000 / 180000) * 100, elapsedMs: 42000, durationMs: 180000, text: '0:42 / 3:00',
  });
  assert.deepEqual(nowPlaying.formatProgress(42000, null), {
    percent: null, elapsedMs: 42000, durationMs: null, text: '0:42',
  });
  assert.deepEqual(nowPlaying.formatProgress(42000, 0), {
    percent: null, elapsedMs: 42000, durationMs: null, text: '0:42',
  });
  assert.deepEqual(nowPlaying.formatProgress(null, 180000), {
    percent: null, elapsedMs: null, durationMs: 180000, text: '--:-- / 3:00',
  });
  assert.deepEqual(nowPlaying.formatProgress(null, null), {
    percent: null, elapsedMs: null, durationMs: null, text: 'Duration unknown',
  });
  assert.deepEqual(nowPlaying.formatProgress(200000, 180000), {
    percent: 100, elapsedMs: 180000, durationMs: 180000, text: '3:00 / 3:00',
  });
  assert.equal(nowPlaying.formatTime(0), '0:00');
  assert.equal(nowPlaying.formatTime(-1), null);

  const doc = document();
  nowPlaying.render({ ...active(), elapsed_ms: 200000, duration_ms: 180000 }, doc);
  const track = doc.getElementById('nowPlaying').children[0];
  assert.equal(track.children[2].value, 100);
  assert.equal(track.children[3].textContent, '3:00 / 3:00');
  assert.equal(track.children.length, 4, 'progress bar and clamped time stay safe');
});

test('polling uses same-origin no-store GET, renders active track and clears on available:false', async () => {
  shared.forget();
  const doc = document();
  const calls = [];
  let payload = active();
  const transport = async (url, options) => {
    calls.push([url, options]);
    return response(payload);
  };
  const session = nowPlaying.init(doc, transport, timers());
  await flush();
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], '/api/v1/media/now-playing');
  assert.equal(calls[0][1].method, 'GET');
  assert.equal(calls[0][1].cache, 'no-store');
  assert.equal(calls[0][1].credentials, 'same-origin');
  assert.equal(calls[0][1].redirect, 'error');
  assert.equal(doc.getElementById('nowPlaying').children.length, 1);
  assert.equal(doc.getElementById('nowPlayingCard').attributes['data-stale'], undefined);
  assert.match(doc.getElementById('nowPlayingMessage').textContent, /Playback info live/);
  assert.ok(shared.retained('now_playing') !== null);

  payload = { available: false };
  await session.refresh();
  assert.equal(doc.getElementById('nowPlaying').children.length, 0);
  assert.equal(doc.getElementById('nowPlayingMessage').textContent, 'Nothing playing.');
  assert.equal(shared.retained('now_playing'), null);
  session.stop();
});

test('503 clears to a calm unavailable state rather than an error banner', async () => {
  shared.forget();
  const doc = document();
  let mode = 'active';
  const transport = async () => {
    if (mode === 'active') return response(active());
    return { ok: false, status: 503, text: async () => { throw new Error('error body must not be read'); } };
  };
  const session = nowPlaying.init(doc, transport, timers());
  await flush();
  assert.equal(doc.getElementById('nowPlaying').children.length, 1);
  mode = '503';
  await session.refresh();
  assert.equal(doc.getElementById('nowPlaying').children.length, 0);
  assert.equal(doc.getElementById('nowPlayingMessage').textContent, 'Playback info unavailable.');
  assert.doesNotMatch(doc.getElementById('nowPlayingMessage').textContent, /Error|exception|fatal/i);
  assert.equal(shared.retained('now_playing'), null);
  session.stop();
});

test('403 evicts the card, retained observation and only that route key', async () => {
  shared.forget();
  shared.remember('system', '{"schema_version":1}', 1000, 1000, 1000);
  const doc = document();
  let denied = false;
  const transport = async () => {
    if (denied) return { ok: false, status: 403, text: async () => { throw new Error('must not read 403 body'); } };
    return response(active());
  };
  const session = nowPlaying.init(doc, transport, timers());
  await flush();
  assert.equal(doc.getElementById('nowPlaying').children.length, 1);
  assert.ok(shared.retained('now_playing') !== null);
  denied = true;
  await session.refresh();
  assert.equal(doc.getElementById('nowPlaying').children.length, 0);
  assert.match(doc.getElementById('nowPlayingMessage').textContent, /403/);
  assert.match(doc.getElementById('nowPlayingMessage').textContent, /denied this request/);
  assert.equal(doc.getElementById('nowPlayingCard').attributes['data-stale'], undefined);
  assert.equal(shared.retained('now_playing'), null);
  assert.ok(shared.retained('system') !== null, '403 must evict only the refused route');
  session.stop();
  shared.forget();
});

test('transient failure keeps the last track only while marked stale', async () => {
  shared.forget();
  const doc = document();
  let fail = false;
  const session = nowPlaying.init(doc, async () => {
    if (fail) return { ok: false, status: 502, text: async () => '' };
    return response(active());
  }, timers());
  await flush();
  fail = true;
  await session.refresh();
  assert.equal(doc.getElementById('nowPlaying').children.length, 1);
  assert.equal(doc.getElementById('nowPlayingCard').attributes['data-stale'], 'true');
  assert.match(doc.getElementById('nowPlayingMessage').textContent, /^Stale \(last seen/);
  assert.match(doc.getElementById('nowPlayingMessage').textContent, /Playback info unavailable/);
  session.stop();
  shared.forget();
});

test('hidden tabs do not poll and stop clears the interval; no metadata storage or logging', async () => {
  shared.forget();
  const doc = document();
  let interval;
  const clocks = {
    ...timers(),
    setInterval: (cb) => { interval = cb; return 9; },
    clearInterval: (id) => { if (id === 9) interval = null; },
  };
  let requests = 0;
  const session = nowPlaying.init(doc, async () => {
    requests++;
    return response({ available: false });
  }, clocks);
  await flush();
  assert.equal(requests, 1);
  doc.hidden = true;
  interval();
  await flush();
  assert.equal(requests, 1);
  doc.hidden = false;
  interval();
  await flush();
  assert.equal(requests, 2);
  session.stop();
  assert.equal(interval, null);

  const source = fs.readFileSync(path.join(__dirname, 'now-playing.js'), 'utf8');
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  const entry = fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8');
  const admin = fs.readFileSync(path.join(__dirname, 'admin.js'), 'utf8');
  assert.ok(entry.includes('./now-playing.js'));
  assert.match(html, /id="nowPlaying"/);
  assert.match(html, /id="nowPlayingMessage"/);
  assert.match(html, /id="reloadNowPlaying"/);
  assert.match(admin, /'reloadNowPlaying'/);
  assert.doesNotMatch(source, /\.innerHTML\s*=|\beval\s*\(|\blocalStorage\b|\bsessionStorage\b|\bindexedDB\b|document\.cookie|\bconsole\s*\./);
  assert.match(source, /\/api\/v1\/media\/now-playing/);
  assert.match(source, /cache: 'no-store'/);
  assert.match(source, /credentials: 'same-origin'/);
});
