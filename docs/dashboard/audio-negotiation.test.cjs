'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
require('./deep-tools.js');
const negotiation = require('./audio-negotiation.js');
const { decodeAudioFormatMask: decode, validate, hops, explainFallback, explainIssue, init } = negotiation;

const NOW = Date.parse('2026-12-01T00:00:00Z');
const hex = (...bits) => '0x' + bits.reduce((m, b) => m | (1n << BigInt(b)), 0n).toString(16);
const sample = () => ({
  schema_version: 1, sampled_at: '2026-12-01T00:00:00Z', realtime_codec: 'opus', codec_profile: 'auto',
  fallback_enabled: true, fallback_applied: true, buffer_ms_target: 0,
  active_stream: { stream_type: 'main_audio', audio_type: 'telephony', negotiated_format: hex(28), duplex: true, playing: false, recorder_ready: null },
  car_raw_formats: [{ stream_type: 'main_audio', audio_type: 'any', input_mask: null, output_mask: hex(4, 11) }],
  filtered_formats: [{ stream_type: 'main_audio', audio_type: 'telephony', input_mask: '0x0', output_mask: hex(4) }],
  issues: [{ stream_type: 'main_high_audio', audio_type: 'media', missing: 'media_aac_lc' }],
  recent_events: [{ at: '2026-12-01T00:00:00Z', event: 'setup' }],
});
const check = (d, now = NOW) => validate(JSON.stringify(d), now);

test('masks decode to verified AudioFormat chips; unknown is distinct from empty', () => {
  assert.deepEqual(decode(hex(4, 11, 26, 23, 28)), ['PCM 16k mono', 'PCM 44.1k stereo', 'AAC-LC 48k stereo', 'AAC-ELD 16k mono', 'Opus 16k mono']);
  assert.deepEqual(decode(hex(17, 94, 127)), ['PCM 48k 24-bit stereo', 'PCM float 9.1.6', 'Unknown format (bit 127)']);
  assert.deepEqual(decode(hex(0, 36)), ['Unknown format (bit 0)', 'Unknown format (bit 36)']);
  assert.deepEqual(decode('0x0'), []);
  for (const bad of [null, undefined, '', '0x', '12', 4, '0xZZ', '0x' + 'f'.repeat(33)]) assert.equal(decode(bad), null, String(bad));
});

test('chip table matches the bit constants in the Rust source', () => {
  const source = fs.readFileSync(path.join(__dirname, '../../carplay/catplay_carplay/src/msg/streams.rs'), 'utf8');
  const bits = [...source.matchAll(/const (PCM|AAC_LC|AAC_ELD|OPUS)_\w+\s*=\s*1u128\s*<<\s*(\d+)/g)];
  assert.ok(bits.length > 30, `only ${bits.length} constants parsed`);
  const prefix = { PCM: 'PCM', AAC_LC: 'AAC-LC', AAC_ELD: 'AAC-ELD', OPUS: 'Opus' };
  for (const [, family, bit] of bits) assert.ok(negotiation.FORMATS[bit].startsWith(prefix[family]), `bit ${bit}`);
});

test('validation is strict, keeps null and 0 apart, and rejects stale reports', () => {
  assert.equal(check(sample()).buffer_ms_target, 0);
  const nulls = { ...sample(), realtime_codec: null, codec_profile: null, fallback_enabled: null, fallback_applied: null, buffer_ms_target: null, active_stream: null };
  assert.equal(check(nulls).active_stream, null);
  const corruptions = [
    (d) => { d.schema_version = 2; }, (d) => { delete d.issues; }, (d) => { d.device_id = 'x'; },
    (d) => { d.realtime_codec = 'mp3'; }, (d) => { d.buffer_ms_target = -1; }, (d) => { d.fallback_applied = 'no'; },
    (d) => { d.active_stream.extra = 1; }, (d) => { d.active_stream.negotiated_format = 16; },
    (d) => { d.car_raw_formats[0].stream_type = '<img>'; }, (d) => { d.issues[0].missing = 'other'; },
    (d) => { d.recent_events = Array(9).fill(d.recent_events[0]); },
    (d) => { d.filtered_formats = Array(13).fill(d.filtered_formats[0]); },
    (d) => { d.sampled_at = '2026-02-30T00:00:00Z'; },
  ];
  for (const corrupt of corruptions) {
    const d = sample(); corrupt(d);
    assert.throws(() => check(d), /Invalid/, corrupt.toString());
  }
  assert.throws(() => validate(' '.repeat(9000), NOW), /Invalid/);
  assert.throws(() => check(sample(), NOW + 61000), (e) => e.freshness === 'stale');
});

test('hops and explanations never invent values', () => {
  for (const [, note] of hops(null, null)) assert.match(note, /Unknown/);
  for (const [, note] of hops(null, null)) assert.doesNotMatch(note, /\b0\b|Yes|No\b/);
  assert.match(hops(sample(), null)[3][1], /Target: 0 ms · Playing: No · Recorder ready: Unknown/);
  assert.match(explainFallback({ ...sample(), fallback_applied: null }), /did not report/);
  assert.match(explainFallback(sample()), /Opus/);
  assert.match(explainIssue(sample().issues[0]), /AAC-LC/);
});

function page() {
  const els = new Map();
  const mk = () => ({ children: [], textContent: '', events: new Map(), append(...n) { this.children.push(...n); },
    replaceChildren(...n) { this.children = n; }, addEventListener(n, f) { this.events.set(n, f); } });
  const doc = { hidden: false, createElement: mk, addEventListener() {}, getElementById(id) { if (!els.has(id)) els.set(id, mk()); return els.get(id); } };
  const text = (node) => [node.textContent, ...node.children.map(text)].join(' ');
  return { doc, text: (id) => text(doc.getElementById(id)) };
}
const flush = () => new Promise((r) => setImmediate(r));
const timers = () => { const fns = []; return { fns, setTimeout: (f) => fns.push(f), clearTimeout() {} }; };
const reply = (status, body) => ({ ok: status === 200, status, headers: { get: () => null }, text: async () => body });

test('a good report renders, then expires to Unknown', async () => {
  const { doc, text } = page(), t = timers(), calls = [];
  init(doc, async (url, o) => { calls.push([url, o.method]); return reply(200, JSON.stringify(sample())); }, () => NOW, t);
  await flush(); await flush();
  assert.deepEqual(calls, [[negotiation.URL, 'GET']]);
  assert.match(text('audioCarOffered'), /PCM 16k mono, PCM 44\.1k stereo/);
  assert.match(text('audioActive'), /Opus 16k mono/);
  t.fns.at(-1)();
  assert.match(text('audioNegotiationMessage'), /stale/);
  assert.doesNotMatch(text('audioCarOffered'), /PCM/);
});

test('404, 503, invalid and network failures degrade to an honest unavailable message', async () => {
  for (const [transport, pattern] of [
    [async () => reply(404, ''), /404/], [async () => reply(503, ''), /503/],
    [async () => reply(200, '{}'), /unavailable/], [async () => { throw new Error('offline'); }, /unavailable/],
  ]) {
    const { doc, text } = page();
    init(doc, transport, () => NOW, timers());
    await flush(); await flush();
    assert.match(text('audioNegotiationMessage'), pattern);
    assert.match(text('audioCarOffered'), /Unknown/);
    assert.match(text('audioHops'), /Target: Unknown/);
  }
});
