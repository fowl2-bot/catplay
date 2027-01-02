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
    this.src = '';
    this.alt = '';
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
const JPEG = [0xff, 0xd8, 0xff, 0x00, 0x01, 0x02];
const PNG = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01];
function binaryResponse(bytes, options = {}) {
  const { status = 200, contentType = 'image/jpeg', contentLength } = options;
  const headers = new Map();
  if (contentType !== undefined && contentType !== null) headers.set('content-type', contentType);
  if (contentLength !== undefined) headers.set('content-length', String(contentLength));
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: (name) => headers.get(String(name).toLowerCase()) ?? null },
    arrayBuffer: async () => {
      if (bytes === undefined) throw new Error('error body must not be read');
      return Uint8Array.from(bytes).buffer;
    },
  };
}
function blobResponse(bytes, contentType = 'image/jpeg') {
  const blob = new Blob([Uint8Array.from(bytes)], { type: contentType });
  return {
    ok: true,
    status: 200,
    headers: { get: (name) => String(name).toLowerCase() === 'content-type' ? contentType : null },
    blob: async () => blob,
  };
}
function mockObjectUrls() {
  const originalCreate = URL.createObjectURL;
  const originalRevoke = URL.revokeObjectURL;
  let next = 0;
  const created = [];
  const revoked = [];
  URL.createObjectURL = (blob) => {
    const url = `blob:test-art-${++next}`;
    created.push({ url, blob });
    return url;
  };
  URL.revokeObjectURL = (url) => { revoked.push(url); };
  return {
    created,
    revoked,
    restore() {
      URL.createObjectURL = originalCreate;
      URL.revokeObjectURL = originalRevoke;
    },
  };
}
function findArt(doc) {
  const visit = (node) => {
    if (node.tagName === 'img' && String(node.className).includes('now-playing-art')) return node;
    for (const child of node.children) {
      const found = visit(child);
      if (found) return found;
    }
    return null;
  };
  return visit(doc.getElementById('nowPlaying'));
}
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

test('active track renders every media field as escaped text with a hidden art slot', () => {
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
  const art = track.children[4];
  assert.equal(art.tagName, 'img');
  assert.equal(art.alt, '');
  assert.equal(art.attributes.alt, '');
  assert.equal(art.hidden, true);
  assert.equal(art.attributes.hidden, '');
  assert.equal(art.src, '');
  assert.equal(area.children.some((node) => node.tagName === 'script'), false);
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
  assert.equal(track.children.length, 5, 'progress bar, clamped time and hidden art slot stay safe');
});

test('polling fetches text then validation-gated artwork, renders Blob URL and clears on available:false', async () => {
  shared.forget();
  const urls = mockObjectUrls();
  const doc = document();
  const calls = [];
  let payload = active();
  const transport = async (url, options) => {
    calls.push([url, options]);
    if (url === '/api/v1/media/album-art') {
      return binaryResponse(JPEG, { contentType: 'image/jpeg; charset=binary' });
    }
    return response(payload);
  };
  const session = nowPlaying.init(doc, transport, timers());
  try {
    await flush();
    assert.equal(calls.length, 2);
    assert.equal(calls[0][0], '/api/v1/media/now-playing');
    assert.equal(calls[0][1].method, 'GET');
    assert.equal(calls[0][1].cache, 'no-store');
    assert.equal(calls[0][1].credentials, 'same-origin');
    assert.equal(calls[0][1].redirect, 'error');
    assert.equal(calls[1][0], '/api/v1/media/album-art');
    assert.equal(calls[1][1].method, 'GET');
    assert.equal(calls[1][1].cache, 'no-store');
    assert.equal(calls[1][1].credentials, 'same-origin');
    assert.equal(calls[1][1].redirect, 'error');
    assert.equal(doc.getElementById('nowPlaying').children.length, 1);
    assert.equal(doc.getElementById('nowPlayingCard').attributes['data-stale'], undefined);
    assert.match(doc.getElementById('nowPlayingMessage').textContent, /Playback info live/);
    assert.ok(shared.retained('now_playing') !== null);
    const art = findArt(doc);
    assert.ok(art);
    assert.equal(art.alt, '');
    assert.equal(art.hidden, false);
    assert.equal(art.attributes.hidden, undefined);
    assert.equal(art.src, urls.created[0].url);
    assert.equal(urls.created[0].blob.type, 'image/jpeg');
    assert.equal(urls.created[0].blob.size, JPEG.length);
    assert.deepEqual(urls.revoked, []);

    payload = { available: false };
    await session.refresh();
    assert.equal(calls.length, 3, 'available:false does not fetch album art');
    assert.equal(calls[2][0], '/api/v1/media/now-playing');
    assert.deepEqual(urls.revoked, [urls.created[0].url]);
    assert.equal(doc.getElementById('nowPlaying').children.length, 0);
    assert.equal(doc.getElementById('nowPlayingMessage').textContent, 'Nothing playing.');
    assert.equal(shared.retained('now_playing'), null);
  } finally {
    session.stop();
    urls.restore();
  }
});

test('album art accepts JPEG and PNG magic, bounded 256 KiB, and hides invalid responses calmly', async () => {
  shared.forget();
  const urls = mockObjectUrls();
  const makeSession = async (artFactory) => {
    const doc = document();
    const calls = [];
    const transport = async (url, options) => {
      calls.push([url, options]);
      if (url === '/api/v1/media/album-art') return artFactory();
      return response(active());
    };
    const session = nowPlaying.init(doc, transport, timers());
    await flush();
    return { doc, calls, session };
  };
  const validCases = [
    ['jpeg', () => binaryResponse(JPEG, { contentType: 'image/jpeg' })],
    ['png', () => binaryResponse(PNG, { contentType: 'image/png; version=1' })],
    ['blob fallback', () => blobResponse(PNG, 'image/png')],
    ['stream response', () => new Response(Uint8Array.from(PNG), {
      status: 200, headers: { 'content-type': 'image/png' },
    })],
    ['exact max', () => {
      const bytes = new Uint8Array(262144);
      bytes.set([0xff, 0xd8, 0xff]);
      return binaryResponse(bytes, { contentType: 'image/jpeg' });
    }],
  ];
  try {
    for (const [name, artFactory] of validCases) {
      const before = urls.created.length;
      const { doc, calls, session } = await makeSession(artFactory);
      try {
        assert.equal(calls.length, 2, name);
        assert.equal(urls.created.length, before + 1, name);
        const art = findArt(doc);
        assert.equal(art.hidden, false, name);
        assert.equal(art.alt, '', name);
        assert.equal(art.src, urls.created.at(-1).url, name);
        assert.equal(doc.getElementById('nowPlaying').children[0].children[0].children[0].textContent, 'Night Drive');
      } finally {
        session.stop();
      }
    }
    const invalidCases = [
      ['empty body', () => binaryResponse([], { contentType: 'image/jpeg' })],
      ['oversized', () => {
        const bytes = new Uint8Array(262145);
        bytes.set([0xff, 0xd8, 0xff]);
        return binaryResponse(bytes, { contentType: 'image/jpeg' });
      }],
      ['content-length oversized', () => binaryResponse(undefined, {
        contentType: 'image/jpeg', contentLength: 262145,
      })],
      ['missing content type', () => binaryResponse(JPEG, { contentType: null })],
      ['wrong mime', () => binaryResponse(JPEG, { contentType: 'image/gif' })],
      ['mime prefix mismatch', () => binaryResponse(JPEG, { contentType: 'image/jpegx' })],
      ['mime and magic mismatch', () => binaryResponse(JPEG, { contentType: 'image/png' })],
      ['bad jpeg magic', () => binaryResponse([0xff, 0xd8, 0x00, 0x01], { contentType: 'image/jpeg' })],
      ['short png magic', () => binaryResponse([0x89, 0x50, 0x4e, 0x47], { contentType: 'image/png' })],
      ['404', () => ({ ok: false, status: 404, arrayBuffer: async () => { throw new Error('must not read'); } })],
      ['503', () => ({ ok: false, status: 503, arrayBuffer: async () => { throw new Error('must not read'); } })],
      ['201', () => binaryResponse(JPEG, { status: 201, contentType: 'image/jpeg' })],
      ['204', () => binaryResponse([], { status: 204, contentType: 'image/jpeg' })],
      ['network error', () => { throw new Error('offline'); }],
    ];
    for (const [name, artFactory] of invalidCases) {
      const before = urls.created.length;
      const { doc, calls, session } = await makeSession(artFactory);
      try {
        assert.equal(calls.length, 2, name);
        assert.equal(urls.created.length, before, name);
        const art = findArt(doc);
        assert.equal(art.hidden, true, name);
        assert.equal(art.src, '', name);
        const track = doc.getElementById('nowPlaying').children[0];
        assert.equal(track.children[0].children[0].textContent, 'Night Drive', name);
        assert.equal(doc.getElementById('nowPlayingMessage').textContent, 'Playback info live', name);
        assert.equal(doc.getElementById('nowPlaying').children.length, 1, name);
      } finally {
        session.stop();
      }
    }
  } finally {
    urls.restore();
  }
});

test('artwork replacement, failures, 403 and teardown always revoke previous object URLs', async () => {
  shared.forget();
  const urls = mockObjectUrls();
  const doc = document();
  const calls = [];
  let artMode = 'jpeg';
  const transport = async (url, options) => {
    calls.push([url, options]);
    if (url !== '/api/v1/media/album-art') return response(active());
    if (artMode === 'jpeg') return binaryResponse(JPEG, { contentType: 'image/jpeg' });
    if (artMode === 'png') return binaryResponse(PNG, { contentType: 'image/png' });
    if (artMode === '503') return { ok: false, status: 503 };
    if (artMode === '403') return { ok: false, status: 403 };
    return binaryResponse(JPEG, { contentType: 'image/jpeg' });
  };
  const session = nowPlaying.init(doc, transport, timers());
  try {
    await flush();
    assert.equal(urls.created.length, 1);
    assert.equal(findArt(doc).hidden, false);
    const first = urls.created[0].url;

    artMode = 'png';
    await session.refresh();
    assert.equal(urls.created.length, 2);
    assert.deepEqual(urls.revoked, [first]);
    const second = urls.created[1].url;
    assert.equal(findArt(doc).src, second);

    artMode = '503';
    await session.refresh();
    assert.deepEqual(urls.revoked, [first, second]);
    assert.equal(findArt(doc).hidden, true);
    assert.equal(findArt(doc).src, '');
    assert.equal(doc.getElementById('nowPlaying').children.length, 1, 'metadata survives art 503');
    assert.equal(doc.getElementById('nowPlayingMessage').textContent, 'Playback info live');

    artMode = 'jpeg';
    await session.refresh();
    assert.equal(urls.created.length, 3);
    const third = urls.created[2].url;
    assert.equal(findArt(doc).hidden, false);
    assert.equal(findArt(doc).src, third);

    artMode = '403';
    await session.refresh();
    assert.deepEqual(urls.revoked, [first, second, third]);
    const art = findArt(doc);
    assert.equal(art.hidden, true);
    assert.equal(art.src, '');
    assert.equal(art.attributes.src, undefined);
    assert.equal(doc.getElementById('nowPlaying').children.length, 1);
    assert.equal(doc.getElementById('nowPlayingMessage').textContent, 'Playback info live');

    artMode = 'jpeg';
    await session.refresh();
    const fourth = urls.created.at(-1).url;
    assert.equal(findArt(doc).src, fourth);
    session.stop();
    assert.equal(urls.revoked.at(-1), fourth);
    assert.equal(findArt(doc).hidden, true);
    assert.equal(findArt(doc).src, '');
    const count = urls.revoked.length;
    session.stop();
    assert.equal(urls.revoked.length, count, 'stop is idempotent');
  } finally {
    session.stop();
    urls.restore();
  }
});

test('refresh keeps artwork visible while replacement is in flight and swaps atomically', async () => {
  shared.forget();
  const urls = mockObjectUrls();
  const doc = document();
  let mode = 'jpeg';
  let release;
  const pending = new Promise((resolve) => { release = resolve; });
  const transport = async (url) => {
    if (url !== '/api/v1/media/album-art') return response(active());
    if (mode === 'jpeg') return binaryResponse(JPEG, { contentType: 'image/jpeg' });
    if (mode === 'pending') {
      await pending;
      return binaryResponse(PNG, { contentType: 'image/png' });
    }
    return { ok: false, status: 503 };
  };
  const session = nowPlaying.init(doc, transport, timers());
  try {
    await flush();
    const first = urls.created[0].url;
    assert.equal(findArt(doc).src, first);
    assert.equal(findArt(doc).hidden, false);
    mode = 'pending';
    const refreshing = session.refresh();
    await flush();
    const during = findArt(doc);
    assert.equal(urls.created.length, 1, 'replacement not created before response lands');
    assert.deepEqual(urls.revoked, [], 'old artwork not revoked before replacement');
    assert.equal(during.hidden, false, 'old artwork stays visible during refresh');
    assert.equal(during.src, first);
    assert.equal(doc.getElementById('nowPlaying').children.length, 1);
    release();
    await refreshing;
    assert.equal(urls.created.length, 2);
    assert.deepEqual(urls.revoked, [first]);
    assert.equal(findArt(doc).hidden, false);
    assert.equal(findArt(doc).src, urls.created[1].url);
  } finally {
    release?.();
    session.stop();
    urls.restore();
  }
});

test('pagehide clears and revokes current artwork', async () => {
  shared.forget();
  const urls = mockObjectUrls();
  const doc = document();
  const transport = async (url) => url === '/api/v1/media/album-art'
    ? binaryResponse(JPEG, { contentType: 'image/jpeg' })
    : response(active());
  const session = nowPlaying.init(doc, transport, timers());
  try {
    await flush();
    const url = urls.created[0].url;
    assert.equal(findArt(doc).src, url);
    assert.equal(typeof doc.events.get('pagehide'), 'function');
    doc.events.get('pagehide')();
    assert.deepEqual(urls.revoked, [url]);
    assert.equal(findArt(doc).hidden, true);
    assert.equal(findArt(doc).src, '');
  } finally {
    session.stop();
    urls.restore();
  }
});

test('pagehide and stop abort in-flight album-art fetch and clear current artwork', async () => {
  const urls = mockObjectUrls();
  try {
    for (const action of ['pagehide', 'stop']) {
      shared.forget();
      const doc = document();
      let phase = 'jpeg';
      let requested;
      const requestSeen = new Promise((resolve) => { requested = resolve; });
      let pendingSignal;
      const transport = (url, options) => {
        if (url !== '/api/v1/media/album-art') return Promise.resolve(response(active()));
        if (phase === 'jpeg') return Promise.resolve(binaryResponse(JPEG, { contentType: 'image/jpeg' }));
        pendingSignal = options.signal;
        requested();
        return new Promise((_, reject) => {
          options.signal.addEventListener('abort', () => {
            reject(Object.assign(new Error('Aborted'), { name: 'AbortError' }));
          }, { once: true });
        });
      };
      const session = nowPlaying.init(doc, transport, timers());
      await flush();
      const first = urls.created.at(-1).url;
      assert.equal(findArt(doc).src, first, action);
      phase = 'pending';
      const refreshing = session.refresh();
      await requestSeen;
      assert.equal(pendingSignal.aborted, false, action);
      if (action === 'pagehide') {
        assert.equal(typeof doc.events.get('pagehide'), 'function');
        doc.events.get('pagehide')();
      } else {
        session.stop();
      }
      assert.equal(pendingSignal.aborted, true, action);
      assert.equal(urls.revoked.at(-1), first, action);
      assert.equal(findArt(doc).hidden, true, action);
      assert.equal(findArt(doc).src, '', action);
      await refreshing;
      session.stop();
    }
  } finally {
    urls.restore();
  }
});

test('503 clears to a calm unavailable state rather than an error banner', async () => {
  shared.forget();
  const doc = document();
  let mode = 'active';
  const transport = async (url) => {
    if (url === '/api/v1/media/album-art') return { ok: false, status: 404 };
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
  const transport = async (url) => {
    if (url === '/api/v1/media/album-art') return { ok: false, status: 404 };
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
  const urls = mockObjectUrls();
  const doc = document();
  let fail = false;
  const transport = async (url) => {
    if (url === '/api/v1/media/album-art') return binaryResponse(JPEG, { contentType: 'image/jpeg' });
    if (fail) return { ok: false, status: 502, text: async () => '' };
    return response(active());
  };
  const session = nowPlaying.init(doc, transport, timers());
  try {
    await flush();
    assert.equal(findArt(doc).hidden, false);
    fail = true;
    await session.refresh();
    assert.equal(doc.getElementById('nowPlaying').children.length, 1);
    assert.equal(doc.getElementById('nowPlayingCard').attributes['data-stale'], 'true');
    assert.match(doc.getElementById('nowPlayingMessage').textContent, /^Stale \(last seen/);
    assert.match(doc.getElementById('nowPlayingMessage').textContent, /Playback info unavailable/);
    assert.equal(findArt(doc).hidden, true);
    assert.deepEqual(urls.revoked, [urls.created[0].url]);
  } finally {
    session.stop();
    urls.restore();
  }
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
  const session = nowPlaying.init(doc, async (url) => {
    requests++;
    assert.equal(url, '/api/v1/media/now-playing');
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
  assert.match(html, /img-src blob:/);
  assert.match(html, /\.now-playing-art\s*\{[^}]*object-fit\s*:\s*cover/);
  assert.match(html, /\.now-playing-art\[hidden\]\s*\{\s*display\s*:\s*none/);
  assert.match(admin, /'reloadNowPlaying'/);
  assert.doesNotMatch(source, /\.innerHTML\s*=|\beval\s*\(|\blocalStorage\b|\bsessionStorage\b|\bindexedDB\b|document\.cookie|\bconsole\s*\./);
  assert.match(source, /\/api\/v1\/media\/now-playing/);
  assert.match(source, /\/api\/v1\/media\/album-art/);
  assert.match(source, /cache: 'no-store'/);
  assert.match(source, /credentials: 'same-origin'/);
  assert.match(source, /redirect: 'error'/);
  assert.match(source, /new Blob\(/);
  assert.match(source, /URL\.createObjectURL/);
  assert.match(source, /URL\.revokeObjectURL/);
  assert.match(source, /262144/);
  assert.match(source, /bytes\[0\] === 0xff && bytes\[1\] === 0xd8 && bytes\[2\] === 0xff/);
  assert.match(source, /addEventListener\('pagehide'/);
  assert.doesNotMatch(source, /beforeunload|['"]unload['"]/);
});
