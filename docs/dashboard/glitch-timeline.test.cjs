'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { createTimeline, MAX_EVENTS } = require('./glitch-timeline.js');

function doc() {
  const nodes = new Map();
  const node = () => ({ textContent: '', value: '', hidden: false, children: [], events: new Map(),
    addEventListener(k, fn) { this.events.set(k, fn); }, append(...v) { this.children.push(...v); },
    replaceChildren() { this.children = []; } });
  return { hidden: false, createElement: node,
    getElementById(id) { if (!nodes.has(id)) nodes.set(id, node()); return nodes.get(id); } };
}
function setup(prefs = null) {
  const document = doc();
  let time = Date.parse('2026-12-01T00:00:00Z');
  let stamp = 0;
  const timeline = createTimeline(document, () => (time += 1000), prefs);
  const el = (id) => document.getElementById(id);
  const rows = () => el('glitchList').children.map((li) => li.children.map((c) => c.textContent));
  const wifi = (disconnects, state = 'connected') => timeline.wifi({ sampled_at: `w${++stamp}`, state, disconnects });
  const audio = (underruns, overruns) => timeline.audio({ sampled_at: `a${++stamp}`, underruns, overruns });
  const choose = (value) => { el('glitchFilter').value = value; el('glitchFilter').events.get('change')(); };
  return { document, timeline, el, rows, wifi, audio, choose };
}

test('starts empty and a first counter reading is only a baseline', () => {
  const t = setup();
  assert.equal(t.el('glitchEmpty').textContent, 'No observed events yet.');
  assert.equal(t.el('glitchEmpty').hidden, false);
  t.wifi(9); t.audio(5, 3);
  assert.deepEqual(t.rows(), []);
  assert.equal(t.el('glitchCount').textContent, '0 events');
});

test('merges all sources newest first with plain-English deltas and category filters', () => {
  const t = setup();
  t.wifi(1); t.audio(0, 0);
  t.timeline.session({ time: '2026-12-01T00:00:02.500Z', type: 'connection', text: 'Phone: Connected → Waiting' });
  t.wifi(3, 'disconnected'); t.audio(1, 2);
  assert.deepEqual(t.rows().map((r) => r[1].split(' · ')[0]), ['Audio', 'Wi-Fi', 'Session']);
  assert.equal(t.rows()[1][1], 'Wi-Fi · Radio state changed from connected to disconnected; ' +
    '2 more station disconnects (counter 1 to 3) since the reading at 2026-12-01T00:00:01.000Z');
  assert.match(t.rows()[0][1], /1 more PCM underrun \(counter 0 to 1\); 2 more PCM overruns \(counter 0 to 2\)/);
  t.choose('wifi');
  assert.equal(t.rows().length, 1);
  assert.equal(t.el('glitchCount').textContent, '1 of 3 events');
  t.choose('session');
  assert.match(t.rows()[0][1], /Phone: Connected/);
  t.choose('audio');
  assert.equal(t.rows().length, 1);
  t.timeline.clear('audio');
  assert.equal(t.el('glitchEmpty').textContent, 'No observed events in this category.');
  t.choose('all');
  assert.equal(t.rows().length, 2);
  t.el('glitchClear').events.get('click')();
  assert.deepEqual(t.rows(), []);
});

test('unknown, reset, repeated, hidden or interrupted readings never fabricate a delta', () => {
  const t = setup();
  t.wifi(5); t.wifi(null); t.wifi(8); // unknown breaks the counter comparison
  t.wifi(2); // reset
  t.timeline.wifiUnavailable(); t.wifi(20);
  t.document.hidden = true; t.wifi(30); t.document.hidden = false;
  t.audio(5, 5); t.audio(null, 5); t.audio(9, 5); t.audio(0, 0);
  t.timeline.audioUnavailable(); t.audio(50, 50);
  t.timeline.audio({ sampled_at: 'same', underruns: 50, overruns: 50 });
  t.timeline.audio({ sampled_at: 'same', underruns: 60, overruns: 50 });
  assert.deepEqual(t.rows(), []);
});

test('ring is bounded and follows the tab history preference', () => {
  let state = { history: true, historyMax: MAX_EVENTS };
  let changed;
  const t = setup({ get: () => state, onChange(fn) { changed = fn; } });
  for (let i = 0; i <= MAX_EVENTS + 20; i++) t.audio(i, 0);
  assert.equal(t.timeline.events.length, MAX_EVENTS);
  state = { history: true, historyMax: 32 }; changed();
  assert.equal(t.rows().length, 32);
  state = { history: false, historyMax: 32 }; changed();
  t.audio(999, 0); t.timeline.session({ time: '2026-12-01T00:00:00Z', text: 'x' });
  assert.deepEqual(t.rows(), []);
  assert.equal(t.el('glitchEmpty').textContent, 'Tab activity history is turned off.');
});

test('markup stays inert and the module has no persistence, network or HTML sinks', () => {
  const t = setup();
  t.timeline.session({ time: '2026-12-01T00:00:00Z', text: '<img src=x onerror=alert(1)>' });
  assert.equal(t.rows()[0][1], 'Session · <img src=x onerror=alert(1)>');
  const source = fs.readFileSync(require.resolve('./glitch-timeline.js'), 'utf8');
  assert.doesNotMatch(source, /innerHTML|insertAdjacentHTML|localStorage|sessionStorage|indexedDB|cookie|\bfetch\b/);
});
