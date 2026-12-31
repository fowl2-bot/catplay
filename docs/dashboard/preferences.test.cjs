'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
require('./overview.js');
const prefsApi = require('./preferences.js');
const catalog = require('./settings-catalog.js');
const troubleshoot = require('./troubleshoot.js');
const quick = require('./quick-actions.js');
const support = require('./support.js');
const phones = require('./phone-identifiers.js');
const { createHistory } = require('./activity.js');
const flush = () => new Promise((r) => setImmediate(r));
const sample = () => JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8'));
const mem = (seed) => { const m = new Map(seed ? [[prefsApi.STORAGE_KEY, seed]] : []); return { getItem: (k) => m.get(k) ?? null, setItem: (k, v) => m.set(k, v), m }; };
const bool = (name, value) => ({ name, type: 'bool', value });

test('catalog labels known keys, groups them, and leaves unknown keys as Other', () => {
  for (const k of ['native_dashboard', 'force_avc', 'pause_auto_connect', 'unify_device_names', 'ssh_enabled',
    'allow_phone_identifiers', 'allow_log_export', 'allow_quick_actions']) {
    assert.ok(catalog.known(k), k);
    assert.ok(catalog.KEYS[k].label && catalog.KEYS[k].help && catalog.KEYS[k].when, k);
  }
  assert.match(catalog.KEYS.ssh_enabled.when, /immediately/i);
  assert.match(catalog.KEYS.unify_device_names.when, /next boot/i);
  assert.match(catalog.KEYS.allow_log_export.help, /diagnostics\/logs/);
  assert.match(catalog.KEYS.allow_log_export.help, /flight recorder/i);
  assert.equal(catalog.groupOf('video_fps'), 'other');
  const order = catalog.arrange([{ name: 'video_fps' }, { name: 'ssh_enabled' }]).map((p) => p.name);
  assert.deepEqual(order, ['ssh_enabled', 'video_fps']);
});

test('preferences persist, round-trip and restore defaults', () => {
  const storage = mem();
  const a = prefsApi.create(storage);
  a.set({ paused: true, refreshSeconds: 30, hidden: ['usb', 'audio'], history: false, historyMax: 32 });
  const b = prefsApi.create(storage);
  assert.deepEqual(b.get(), { hidden: ['usb', 'audio'], paused: true, refreshSeconds: 30, history: false, historyMax: 32, show_protocol_notes: true });
  assert.equal(b.refreshMs(), null);
  b.reset();
  assert.deepEqual(prefsApi.create(storage).get(), prefsApi.DEFAULTS);
  assert.equal(prefsApi.create(storage).refreshMs(), 6000);
});

test('malformed, hostile or throwing storage falls back to safe defaults', () => {
  for (const raw of ['{', 'null', '[]', '{"v":2}', JSON.stringify({ v: 1, hidden: ['status', 'settings', 'recovery', 'nope'], refreshSeconds: 1, historyMax: 5, paused: 'yes' })]) {
    const s = prefsApi.create(mem(raw)).get();
    assert.deepEqual(s, prefsApi.DEFAULTS, raw);
  }
  const bad = prefsApi.create({ getItem() { throw new Error('x'); }, setItem() { throw new Error('x'); } });
  assert.deepEqual(bad.get(), prefsApi.DEFAULTS);
  bad.set({ paused: true });
  assert.equal(bad.get().paused, true);
  assert.equal(bad.persisted(), false);
});

test('core panels can never be hidden and no identifiers are stored', () => {
  const storage = mem();
  const s = prefsApi.create(storage);
  s.set({ hidden: ['status', 'recovery', 'section-settings', 'settings', 'usb'] });
  assert.deepEqual(s.get().hidden, ['usb']);
  s.setDevice([bool('allow_phone_identifiers', 'false')]);
  assert.doesNotMatch(storage.m.get(prefsApi.STORAGE_KEY), /allow_|mac|device_id/i);
});

test('device features: absent means allowed, true allowed, false blocked, unreadable not blocked', () => {
  const s = prefsApi.create(mem());
  assert.equal(s.allowed('log_export'), true);
  s.setDevice([bool('video_fps', 'true')]);
  assert.equal(s.offered('log_export'), false);
  assert.equal(s.allowed('phone_identifiers'), true);
  s.setDevice([bool('allow_log_export', 'true'), bool('allow_quick_actions', 'false')]);
  assert.equal(s.offered('log_export'), true);
  assert.equal(s.allowed('log_export'), true);
  assert.equal(s.allowed('quick_actions'), false);
  assert.match(s.blockedMessage('quick_actions'), /not admin authentication/);
  assert.equal(s.blockedMessage('log_export'), null);
  s.setDevice([bool('allow_quick_actions', 'true')]);
  assert.equal(s.allowed('quick_actions'), true);
  s.setDevice(null);
  assert.equal(s.allowed('quick_actions'), true);
});

test('guided checks use real signals and mark where to start', () => {
  assert.equal(troubleshoot.checks(null)[0].state, 'problem');
  const d = sample();
  const items = troubleshoot.checks(d);
  assert.equal(items.length, 4);
  d.links.phone_session = 'disconnected';
  const value = (n) => (n === 'pause_auto_connect' ? 'true' : null);
  const phone = troubleshoot.checks(d, value).find((i) => i.id === 'phone');
  assert.notEqual(phone.state, 'ok');
  assert.match(phone.text, /pause_auto_connect/);
  assert.doesNotMatch(troubleshoot.checks(d).find((i) => i.id === 'phone').text, /pause_auto_connect/);
});

test('quick actions: allowed in both directions with no request while blocked', async () => {
  const prefs = prefsApi.create(mem());
  const els = new Map();
  const doc = { getElementById(id) { if (!els.has(id)) els.set(id, { disabled: false, textContent: '', events: new Map(), addEventListener(n, f) { this.events.set(n, f); } }); return els.get(id); } };
  const calls = [];
  const fetcher = async (url, o) => { calls.push([url, o?.method]); return url === '/api/v1/actions' ? { ok: true, text: async () => JSON.stringify({ schema_version: 1, available: ['restart-service'] }) } : { ok: true, status: 202 }; };
  prefs.setDevice([bool('allow_quick_actions', 'false')]);
  const svc = quick.init(doc, fetcher, () => 1, prefs);
  await flush();
  assert.equal(calls.length, 0);
  assert.equal(doc.getElementById('action-restart-service').disabled, true);
  assert.match(doc.getElementById('actionsMessage').textContent, /allow_quick_actions/);
  await svc.run('restart-service');
  assert.equal(calls.length, 0);
  prefs.setDevice([bool('allow_quick_actions', 'true')]);
  await flush();
  assert.equal(calls.length, 1);
  assert.equal(doc.getElementById('action-restart-service').disabled, false);
  prefs.setDevice([bool('allow_quick_actions', 'false')]);
  assert.equal(doc.getElementById('action-restart-service').disabled, true);
});

test('support report: allow_log_export=false omits only the logs fetch', async () => {
  const prefs = prefsApi.create(mem());
  const els = new Map();
  const doc = { getElementById(id) { if (!els.has(id)) els.set(id, { disabled: false, textContent: '', addEventListener(n, f) { this.fn = f; } }); return els.get(id); } };
  const urls = [];
  const transport = async (url) => { urls.push(url); return { ok: false, status: 503 }; };
  const out = [];
  const s = support.init(doc, transport, (_d, text) => out.push(JSON.parse(text)), () => Date.now(), prefs);
  prefs.setDevice([bool('allow_log_export', 'false')]);
  assert.equal(doc.getElementById('downloadReport').disabled, false, 'report stays usable');
  assert.match(doc.getElementById('supportMessage').textContent, /without device logs/);
  await s.exportReport();
  assert.equal(urls.includes('/api/v1/diagnostics/logs'), false);
  assert.ok(urls.length > 3, 'other sections are still requested');
  assert.equal(out.length, 1);
  assert.match(doc.getElementById('supportMessage').textContent, /allow_log_export/);
  urls.length = 0;
  prefs.setDevice([bool('allow_log_export', 'true')]);
  await s.exportReport();
  assert.equal(urls.includes('/api/v1/diagnostics/logs'), true);
});

test('phone identifiers are cleared and blocked when disabled, then allowed again', async () => {
  const prefs = prefsApi.create(mem());
  const els = new Map();
  const mk = () => ({ children: [], disabled: false, hidden: false, open: false, textContent: '', events: new Map(),
    addEventListener(n, f) { this.events.set(n, f); }, append(...n) { this.children.push(...n); }, replaceChildren() { this.children = []; }, click() { this.events.get('click')?.(); } });
  const doc = { hidden: false, createElement: mk, getElementById(id) { if (!els.has(id)) els.set(id, mk()); return els.get(id); }, addEventListener() {} };
  const stamp = new Date().toISOString();
  const body = JSON.stringify({ schema_version: 1, sampled_at: stamp, phones: [{ slot: 1, name: 'Phone', model: null, bluetooth_mac: null, wifi_mac: null, device_id: null }] });
  const calls = [];
  const transport = async (url) => { calls.push(url); return { ok: true, status: 200, headers: { get: () => null }, text: async () => body }; };
  const timers = { setTimeout: () => 1, clearTimeout() {} };
  const s = phones.init(doc, transport, Date.now, timers, prefs);
  s.status({ links: { phone_session: 'connected' } });
  assert.equal(await s.reveal(), true);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length, 1);
  prefs.setDevice([bool('allow_phone_identifiers', 'false')]);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length, 0);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled, true);
  assert.match(doc.getElementById('phoneIdentifiersMessage').textContent, /allow_phone_identifiers/);
  const before = calls.length;
  assert.equal(await s.reveal(), false);
  assert.equal(calls.length, before);
  prefs.setDevice([bool('allow_phone_identifiers', 'true')]);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled, false);
  assert.equal(await s.reveal(), true);
});

test('tab history preference: off clears and stops recording, size trims', () => {
  const prefs = prefsApi.create(mem());
  const els = new Map();
  const mk = () => ({ children: [], textContent: '', append(...n) { this.children.push(...n); }, replaceChildren() { this.children = []; } });
  const doc = { createElement: mk, getElementById(id) { if (!els.has(id)) els.set(id, mk()); return els.get(id); } };
  let t = 0;
  const update = createHistory(doc, () => Date.parse('2026-11-23T00:00:00Z') + (t++) * 1000, null, prefs);
  const d = sample();
  for (let i = 0; i < 50; i++) { d.links.car_usb = i % 2 ? 'connected' : 'unknown'; update(d); }
  assert.equal(doc.getElementById('activityList').children.length, 50);
  prefs.set({ historyMax: 32 });
  assert.equal(doc.getElementById('activityList').children.length, 32);
  prefs.set({ history: false });
  assert.equal(doc.getElementById('activityList').children.length, 0);
  d.links.car_usb = 'disconnected'; update(d);
  assert.equal(doc.getElementById('activityList').children.length, 0);
  prefs.set({ history: true });
  update(d);
  assert.equal(doc.getElementById('activityList').children.length, 1);
});

function actionsDoc() {
  const els = new Map();
  return { getElementById(id) { if (!els.has(id)) els.set(id, { disabled: false, textContent: '', events: new Map(), addEventListener(n, f) { this.events.set(n, f); } }); return els.get(id); } };
}
const actionsFetch = (calls) => async (url) => { calls.push(url); return { ok: true, text: async () => JSON.stringify({ schema_version: 1, available: ['restart-service'] }) }; };

test('quick actions: first list GET waits for /props; disabled means no request at all', async () => {
  const prefs = prefsApi.create(mem());
  const doc = actionsDoc(), calls = [];
  quick.init(doc, actionsFetch(calls), () => 1, prefs);
  await flush();
  assert.equal(calls.length, 0, 'no GET before /props settles');
  assert.match(doc.getElementById('actionsMessage').textContent, /Waiting for device settings/);
  prefs.setDevice([bool('allow_quick_actions', 'false')]);
  await flush();
  assert.equal(calls.length, 0, 'disabled: never fetched');
  const doc2 = actionsDoc(), calls2 = [];
  const p2 = prefsApi.create(mem());
  quick.init(doc2, actionsFetch(calls2), () => 1, p2);
  p2.setDevice([bool('video_fps', 'true')]);
  await flush();
  assert.equal(calls2.length, 1, 'allowed or absent: fetched once settled');
  const doc3 = actionsDoc(), calls3 = [];
  const p3 = prefsApi.create(mem());
  quick.init(doc3, actionsFetch(calls3), () => 1, p3);
  p3.keepDevice(); // /props failed on first read: nothing known, nothing blocked
  await flush();
  assert.equal(calls3.length, 1);
});

test('a failed /props reload keeps confirmed limits; with none confirmed nothing is blocked', () => {
  const s = prefsApi.create(mem());
  s.keepDevice();
  assert.equal(s.allowed('quick_actions'), true);
  s.setDevice([bool('allow_quick_actions', 'false'), bool('allow_log_export', 'true')]);
  s.keepDevice();
  assert.equal(s.allowed('quick_actions'), false, 'transient failure must not re-enable');
  assert.equal(s.allowed('log_export'), true);
  s.setDevice([bool('allow_quick_actions', 'true')]);
  assert.equal(s.allowed('quick_actions'), true, 'a successful read replaces earlier values');
});

test('protocol notes preference persists in the one prefs key and hides the notes', () => {
  const storage = mem();
  const prefs = prefsApi.create(storage);
  const notes = [{ hidden: false }];
  prefsApi.bind(prefs, { getElementById: () => null, querySelectorAll: () => notes });
  assert.equal(prefs.get().show_protocol_notes, true);
  prefs.set({ show_protocol_notes: false });
  assert.equal(notes[0].hidden, true);
  assert.deepEqual([...storage.m.keys()], [prefsApi.STORAGE_KEY]);
  assert.equal(prefsApi.create(storage).get().show_protocol_notes, false);
  assert.equal(prefsApi.create(mem('{"v":1,"show_protocol_notes":"no"}')).get().show_protocol_notes, true);
});
