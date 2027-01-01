'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { plan, render, sessionStep } = require('./overview.js');
const sample = () => JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8'));
const document = () => {
  const map = new Map();
  return { getElementById(id) { if (!map.has(id)) map.set(id, { textContent: '', className: '' }); return map.get(id); } };
};
test('connection guidance uses observed display activity on either screen, not only main', () => {
  const result = plan(sample());
  assert.equal(result.title, 'Display activity observed');
  assert.equal(result.stages[3].label, 'Active observed');
  assert.equal(result.stages[2].label, 'Connected');
});
test('unknown link, phone or display is never inferred as connected or safe', () => {
  const snapshot = sample();
  snapshot.links.car_usb = 'unknown';
  snapshot.links.phone_session = 'unknown';
  snapshot.displays.main = 'unknown';
  snapshot.displays.alternate = 'unknown';
  const result = plan(snapshot);
  assert.match(result.title, /unknown/i);
  assert.equal(result.stages[1].label, 'Unknown');
  assert.equal(result.stages[3].label, 'Unknown');
  assert.match(result.detail, /not treated as connected, failed or safe to use/i);
});
test('guidance puts upstream failure first, then USB then phone', () => {
  const d = sample();
  d.source.availability = 'unavailable';
  assert.match(plan(d).title, /Engine unavailable/);
  d.source.availability = 'available';
  d.links.car_usb = 'disconnected';
  assert.match(plan(d).title, /USB link/);
  d.links.car_usb = 'connected';
  d.links.phone_session = 'disconnected';
  assert.match(plan(d).title, /Phone session disconnected/);
});
test('absent snapshot clears every previous success state', () => {
  const doc = document();
  render(sample(), doc);
  render(null, doc);
  assert.match(doc.getElementById('connectionTitle').textContent, /Waiting for a fresh snapshot/);
  for (const id of ['stageEngineValue','stageUsbValue','stagePhoneValue','stageDisplayValue']) {
    assert.equal(doc.getElementById(id).textContent, 'Unknown');
  }
  assert.match(doc.getElementById('statusBadge').className, /tone-unknown/);
});
test('session strip marks only steps status-v1 can actually show', () => {
  const d = sample();
  assert.equal(sessionStep(d), 'active');
  d.links.phone_session = 'paired';
  assert.equal(sessionStep(d), 'pair');
  d.links.phone_session = 'connecting';
  assert.equal(sessionStep(d), null);
  d.links.phone_session = 'disconnected';
  assert.equal(sessionStep(d), null, 'a disconnect does not prove a teardown was observed');
  assert.equal(sessionStep(null), null);
});
test('a connected session shows Pair as inferred rather than Unknown or observed', () => {
  const doc = document();
  const d = sample();
  for (const display of ['active', 'inactive']) {
    d.displays.main = display; d.displays.alternate = display;
    d.links.phone_session = 'connected';
    render(d, doc);
    assert.equal(doc.getElementById('session-pair-value').textContent, 'Inferred (session connected)');
    assert.equal(doc.getElementById('session-pair').className, 'step tone-muted');
  }
  d.links.phone_session = 'disconnected';
  render(d, doc);
  assert.equal(doc.getElementById('session-pair-value').textContent, 'Unknown');
});

test('a stale snapshot stays readable but never looks live', () => {
  const api = require('./overview.js');
  const snapshot = { source: { availability: 'available' }, links: { car_usb: 'connected', phone_session: 'connected' },
    displays: { main: 'active', alternate: 'inactive' } };
  const nodes = new Map();
  const doc = { getElementById: (id) => { if (!nodes.has(id)) nodes.set(id, {}); return nodes.get(id); } };
  api.render(snapshot, doc, true);
  assert.match(nodes.get('connectionTitle').textContent, /^Last known \(stale\)/);
  assert.equal(nodes.get('stageUsb').className, 'step tone-unknown');
  assert.equal(nodes.get('stageUsbValue').textContent, 'Connected (stale)');
  assert.equal(nodes.get('session-active-value').textContent, 'Observed earlier (stale)');
});
