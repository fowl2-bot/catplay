'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
require('./deep-tools.js');
const negotiation = require('./audio-negotiation.js');
const { decodeAudioFormatMask: decode, validate, hops, explainFallback, explainIssue, init } = negotiation;

const NOW = Date.parse('2026-11-24T07:10:00Z');
const hex = (...bits) => '0x' + bits.reduce((m, b) => m | (1n << BigInt(b)), 0n).toString(16);
/* Verbatim report from the #1116 validator tests (carlinkit-otalib web/tools/deep.rs). */
const FIXTURE = '{"schema_version":1,"sampled_at":"2026-11-24T07:10:00Z","realtime_codec":"aac_eld","codec_profile":"auto","fallback_enabled":true,"fallback_applied":false,"buffer_ms_target":75,"active_stream":{"stream_type":"main_high_audio","audio_type":"media","negotiated_format":"AAC-LC/48000/2:0x800000","duplex":false,"playing":true,"recorder_ready":false},"car_raw_formats":[{"stream_type":"main_audio","audio_type":"default","input":null,"output":"0x8000"}],"filtered_formats":[],"issues":[{"stream_type":"main_audio","audio_type":"telephony","missing":"pcm"}],"recent_events":[{"at":"2026-11-24T07:10:00Z","event":"negotiated"}]}';
const sample = () => JSON.parse(FIXTURE);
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

test('the #1116 report validates byte for byte, including its other legal values', () => {
  assert.deepEqual(validate(FIXTURE, NOW), sample());
  assert.equal(validate(FIXTURE + ' '.repeat(8192 - FIXTURE.length), NOW).schema_version, 1);
  const d = { ...sample(), realtime_codec: 'none', codec_profile: 'pcm_only', buffer_ms_target: 2000, active_stream: null };
  d.car_raw_formats[0].audio_type = 'any';
  d.car_raw_formats[0].output = '0x8A00';
  d.recent_events = ['negotiated', 'stream_setup', 'playing', 'paused', 'stream_stopped']
    .map((event) => ({ at: d.sampled_at, event }));
  assert.equal(check(d).active_stream, null);
});

test('validation rejects anything outside the contract and stale reports', () => {
  const corruptions = [
    (d) => { d.schema_version = 2; }, (d) => { delete d.issues; }, (d) => { d.device_id = 'x'; },
    (d) => { d.realtime_codec = null; }, (d) => { d.realtime_codec = 'mp3'; }, (d) => { d.codec_profile = 'opus'; },
    (d) => { d.codec_profile = null; }, (d) => { d.fallback_enabled = null; }, (d) => { d.fallback_applied = 'no'; },
    (d) => { d.buffer_ms_target = null; }, (d) => { d.buffer_ms_target = -1; }, (d) => { d.buffer_ms_target = 2001; },
    (d) => { d.active_stream.extra = 1; }, (d) => { d.active_stream.negotiated_format = null; },
    (d) => { d.active_stream.negotiated_format = '0x800000'; },
    (d) => { d.active_stream.negotiated_format = 'a b:0x1'; },
    (d) => { d.active_stream.negotiated_format = 'x'.repeat(33) + ':0x1'; },
    (d) => { d.active_stream.playing = null; }, (d) => { d.active_stream.stream_type = 'any'; },
    (d) => { d.car_raw_formats[0] = { stream_type: 'main_audio', audio_type: 'default', input_mask: null, output_mask: '0x1' }; },
    (d) => { delete d.car_raw_formats[0].input; }, (d) => { d.issues[0].missing = 'other'; },
    (d) => { d.recent_events[0].event = 'setup'; },
    (d) => { d.car_raw_formats = Array(13).fill(d.car_raw_formats[0]); },
    (d) => { d.filtered_formats = Array(13).fill(d.car_raw_formats[0]); },
    (d) => { d.issues = Array(17).fill(d.issues[0]); },
    (d) => { d.recent_events = Array(9).fill(d.recent_events[0]); },
    (d) => { d.sampled_at = '2026-02-30T00:00:00Z'; },
  ];
  for (const corrupt of corruptions) {
    const d = sample(); corrupt(d);
    assert.throws(() => check(d), /Invalid/, corrupt.toString());
  }
  assert.throws(() => validate(FIXTURE + ' '.repeat(8193 - FIXTURE.length), NOW), /Invalid/);
  assert.throws(() => validate(FIXTURE, NOW + 61000), (e) => e.freshness === 'stale');
});

test('hops and explanations never invent values', () => {
  for (const [, note] of hops(null, null)) assert.match(note, /Unknown/);
  for (const [, note] of hops(null, null)) assert.doesNotMatch(note, /\b0\b|Yes|No\b/);
  assert.match(hops(sample(), null)[2][1], /Format: AAC-LC 48k stereo · Realtime codec: AAC-ELD/);
  assert.match(hops(sample(), null)[3][1], /Target: 75 ms · Playing: Yes · Recorder ready: No/);
  assert.match(explainFallback(sample()), /^No PCM layout fallback/);
  assert.match(explainFallback({ ...sample(), fallback_enabled: false }), /turned off/);
  assert.match(explainFallback({ ...sample(), fallback_applied: true }), /PCM layout the car advertised/);
  assert.match(explainIssue(sample().issues[0]), /16-bit mono or stereo PCM that the car advertised/);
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

test('a good report renders, then is kept and marked stale', async () => {
  const { doc, text } = page(), t = timers(), calls = [];
  init(doc, async (url, o) => { calls.push([url, o.method]); return reply(200, FIXTURE); }, () => NOW, t);
  await flush(); await flush();
  assert.deepEqual(calls, [[negotiation.URL, 'GET']]);
  assert.match(text('audioCarOffered'), /Out: PCM 48k stereo\s+In: Unknown/);
  assert.match(text('audioActive'), /AAC-LC 48k stereo/);
  t.fns.at(-1)();
  assert.match(text('audioNegotiationMessage'), /Stale \(last seen/);
  assert.match(text('audioCarOffered'), /PCM/);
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
