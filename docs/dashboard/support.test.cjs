'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { makeReport, init } = require('./support.js');
const status = require('./viewer.js');
const diagnostics = require('./diagnostics.js');
const valid = () => {
  const data = JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'),'utf8'));
  data.captured_at = '2026-11-23T08:00:00Z';
  data.revisions.engine = 'SAFE_VERSION_SECRET'; // strictly validated identifier, but intentionally excluded.
  data.platform.board_id = 'SERIAL_987654321';
  return JSON.stringify(data);
};
const now = Date.parse('2026-11-23T08:00:05Z');
const apis = { status, diagnostics };
test('redacted support report excludes board identifiers, firmware revisions and raw input', () => {
  const report = makeReport({ status: valid(), system: null, headunit: null }, now, apis);
  assert.equal(report.status.engine, 'available');
  assert.equal(report.status.links.car_usb, 'connected');
  assert.equal(report.system, null);
  assert.equal(report.headunit, null);
  const raw = JSON.stringify(report);
  assert.doesNotMatch(raw, /SERIAL_|SAFE_VERSION_SECRET|board_id|revisions|raw_log|password|SECRET/i);
});
test('invalid or stale input never gets copied into export', () => {
  const raw = JSON.parse(valid());
  raw.private_note = 'PASSWORD-DO-NOT-SHARE';
  let report = makeReport({ status: JSON.stringify(raw), system: 'broken', headunit: '{"secret":"token"}' }, now, apis);
  assert.equal(report.status, null);
  assert.equal(report.system, null);
  assert.equal(report.headunit, null);
  assert.doesNotMatch(JSON.stringify(report), /PASSWORD|token/);
  raw.captured_at = '2026-01-01T00:00:00Z';
  delete raw.private_note;
  report = makeReport({ status: JSON.stringify(raw), system: null, headunit: null }, now, apis);
  assert.equal(report.status, null);
});
test('export is explicit and performs only three fixed same-origin GETs', async () => {
  const listeners = new Map(), calls = [], downloaded = [];
  const button = { disabled: false, addEventListener: (event, callback) => listeners.set(event, callback) };
  const message = { textContent: '' };
  const doc = { getElementById: (id) => id === 'downloadReport' ? button : message };
  const network = async (url, options) => { calls.push([url, options]); return { ok: url === '/api/v1/status', text: async () => valid() }; };
  const send = async (_doc, text, filename) => downloaded.push([JSON.parse(text), filename]);
  init(doc, network, send, () => now);
  assert.equal(calls.length, 0, 'no background fetch or telemetry');
  await listeners.get('click')();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(calls.map(([url]) => url), ['/api/v1/status', '/api/v1/diagnostics/system', '/api/v1/diagnostics/headunit']);
  assert.ok(calls.every(([, options]) => options.method === 'GET' && options.credentials === 'same-origin' && options.redirect === 'error'));
  assert.equal(downloaded.length, 1);
  assert.equal(downloaded[0][1], 'catplay-support-2026-11-23.json');
  assert.equal(button.disabled, false);
  assert.match(message.textContent, /Redacted report downloaded/);
});

test('epoch device timestamps stay fresh against response Date while report wall time stays the browser clock', async () => {
  const listeners = new Map(), downloaded = [];
  const button = { disabled: false, addEventListener: (event, callback) => listeners.set(event, callback) };
  const message = { textContent: '' };
  const doc = { getElementById: (id) => id === 'downloadReport' ? button : message };
  const epochStatus = JSON.parse(valid());
  epochStatus.captured_at = '1970-01-01T00:00:00Z';
  const network = async (url) => ({
    ok: url === '/api/v1/status',
    headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:00 GMT' : null },
    text: async () => JSON.stringify(epochStatus),
  });
  const send = async (_doc, text, filename) => downloaded.push([JSON.parse(text), filename]);
  init(doc, network, send, () => Date.parse('2026-11-23T08:00:05Z'));
  await listeners.get('click')();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(downloaded.length, 1);
  assert.equal(downloaded[0][1], 'catplay-support-2026-11-23.json');
  assert.notEqual(downloaded[0][0].status, null);
  assert.equal(downloaded[0][0].generated_at, '2026-11-23T08:00:05.000Z');
});
