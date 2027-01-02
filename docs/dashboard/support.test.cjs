'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { makeReport, init, validateLogs } = require('./support.js');
const status = require('./viewer.js');
const diagnostics = require('./diagnostics.js');
const shared = require('./device-response.js');
// Page memory must not leak between tests.
test.beforeEach(() => shared.forget());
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
test('invalid or future input never gets copied; stale input is labelled', () => {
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
  assert.equal(report.status.engine, 'available');
  assert.equal(report.freshness.status.stale, true);
  assert.equal(report.freshness.status.observed_at, '2026-01-01T00:00:00Z');
  shared.forget();
  raw.captured_at = '2026-11-24T00:00:00Z';
  report = makeReport({ status: JSON.stringify(raw), system: null, headunit: null }, now, apis);
  assert.equal(report.status, null);
});
test('export is explicit and performs only fixed same-origin diagnostic GETs', async () => {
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
  assert.deepEqual(calls.map(([url]) => url), [
    '/api/v1/status', '/api/v1/diagnostics/system', '/api/v1/diagnostics/headunit',
    '/api/v1/diagnostics/audio', '/api/v1/diagnostics/audio/pipeline', '/api/v1/diagnostics/audio/negotiation',
    '/api/v1/diagnostics/usb',
    '/api/v1/diagnostics/health', '/api/v1/diagnostics/recovery', '/api/v1/phones',
    '/api/v1/diagnostics/wifi', '/api/v1/firmware', '/api/v1/events',
    '/api/v1/diagnostics/logs', '/api/v1/actions',
  ]);
  assert.ok(calls.every(([, options]) => options.method === 'GET' && options.credentials === 'same-origin' && options.redirect === 'error'));
  assert.equal(downloaded.length, 1);
  assert.equal(downloaded[0][1], 'catplay-support-2026-11-23.json');
  assert.equal(button.disabled, false);
  assert.match(message.textContent, /Diagnostics report downloaded/);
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


test('export includes validated diagnostics sections and bounded log tails', async () => {
  const listeners = new Map(), downloaded = [], calls = [];
  const button = { disabled: false, addEventListener: (event, callback) => listeners.set(event, callback) };
  const message = { textContent: '' };
  const doc = { getElementById: (id) => id === 'downloadReport' ? button : message };
  const stamp = '2026-11-23T08:00:00Z';
  const fixtures = {
    '/api/v1/status': valid(),
    '/api/v1/diagnostics/system': JSON.stringify({
      schema_version: 1, sampled_at: stamp, mem_total_bytes: 536870912,
      mem_available_bytes: 268435456, swap_total_bytes: 0, swap_free_bytes: 0,
      process_rss_bytes: 31457280, process_rss_peak_bytes: 33554432,
      uptime_seconds: 180, load_1: 0.3, load_5: 0.5, load_15: 1.0,
    }),
    '/api/v1/diagnostics/headunit': JSON.stringify({
      schema_version: 1, car_observed_at: stamp, displays: [], displays_truncated: false,
      hid_devices_count: 3, hid_devices_truncated: false,
      car_enabled: { alt_screen: false, hevc: false, view_areas: false,
        corner_masks: false, vehicle_state_protocol: false, session_management: false },
      phone_negotiated: { alt_screen: false, hevc: false, view_areas: false,
        corner_masks: false, vehicle_state_protocol: false, session_management: false },
    }),
    '/api/v1/diagnostics/audio': JSON.stringify({
      schema_version: 1, sampled_at: stamp, stream: 'active', output_route: 'headunit',
      input_route: 'headunit', ducking: 'inactive', sample_rate_hz: 48000, channels: 2,
      buffer_ms: 32, underruns: 0, overruns: 0,
    }),
    '/api/v1/diagnostics/audio/pipeline': JSON.stringify({
      schema_version: 1, sampled_at: stamp, sample_rate_hz: 48000, channels: 2,
      source_queued_ms: 0, output_queued_ms: 0, source_capacity_ms: 100,
      output_capacity_ms: 100, source_overflow_samples: 0, output_overflow_samples: 0,
      transferred_timeline_samples: 4096, transfer_ready: true, trimmed_samples: 1920,
    }),
    '/api/v1/diagnostics/usb': JSON.stringify({
      schema_version: 1, sampled_at: stamp, role: 'device', enumeration: 'configured',
      speed: 'high', vbus_present: true, advertised_ma: 500, resets: 0,
      disconnects: 0, protocol_errors: 0, last_failure: 'none',
    }),
    '/api/v1/diagnostics/health': JSON.stringify({
      schema_version: 1, sampled_at: stamp, uptime_seconds: 180,
      soc_temp_mc: null, service_restarts: null, last_boot_reason: 'unknown',
      watchdog: 'unknown', brownouts: null,
    }),
    '/api/v1/diagnostics/recovery': JSON.stringify({
      schema_version: 1, sampled_at: stamp, boot_medium: 'nand',
      active_slot: 'unknown', fallback_slot: 'unknown', image_integrity: 'unknown',
      recovery_tested: 'unknown', fallback_available: null, last_boot: 'unknown',
    }),
    '/api/v1/phones': JSON.stringify({
      schema_version: 1, sampled_at: stamp, session: 'connected',
      slots: [{ slot: 1, state: 'connected', priority: null, can_select: false }],
    }),
    '/api/v1/diagnostics/wifi': JSON.stringify({
      schema_version: 1, sampled_at: stamp, state: 'connected', mode: 'ap', channel: 44,
      frequency_mhz: 5220, signal_dbm: null, client_count: null, tx_retries: null, disconnects: null,
    }),
    '/api/v1/firmware': JSON.stringify({
      schema_version: 1, sampled_at: stamp, firmware_version: 'c2a-1.0',
      kernel_release: '7.2.13-c2a', rootfs_version: 'erofs-1.0', build_id: '1.0',
      storage_total_bytes: 1000, storage_free_bytes: 500, update_state: 'unknown',
    }),
    '/api/v1/events': JSON.stringify({
      schema_version: 1, truncated: false,
      events: [{ seq: 1, uptime_ms: 1000, source: 'usb', state: 'connected', reason: 'none' }],
    }),
    '/api/v1/diagnostics/logs': JSON.stringify({
      schema_version: 1, sampled_at: stamp,
      catplay: { truncated: false, lines: ['[0.1s INFO audio negotiation: test]'] },
      dmesg: { truncated: false, lines: ['Linux version 7.2.13-c2a'] },
    }),
    '/api/v1/actions': JSON.stringify({ schema_version: 1, available: [] }),
  };
  const network = async (url, options) => {
    calls.push([url, options]);
    const body = fixtures[url];
    return body === undefined ? { ok: false, status: 404, text: async () => '' } :
      { ok: true, status: 200, text: async () => body };
  };
  init(doc, network, async (_doc, text, filename) => downloaded.push([JSON.parse(text), filename]), () => now);
  await listeners.get('click')();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(downloaded.length, 1);
  const report = downloaded[0][0];
  for (const key of ['status', 'system', 'headunit', 'audio', 'audio_pipeline', 'usb', 'health',
    'recovery', 'phones', 'wifi', 'firmware', 'events', 'logs', 'actions']) {
    assert.notEqual(report[key], null, key);
  }
  assert.equal(report.audio.sample_rate_hz, 48000);
  assert.equal(report.audio_pipeline.trimmed_samples, 1920);
  assert.equal(report.logs.catplay.lines[0], '[0.1s INFO audio negotiation: test]');
  assert.equal(report.logs.dmesg.lines[0], 'Linux version 7.2.13-c2a');
  assert.equal(downloaded[0][1], 'catplay-support-2026-11-23.json');
});

const NEGOTIATION_URL = '/api/v1/diagnostics/audio/negotiation';
const negotiation = () => ({
  schema_version: 1, sampled_at: '2026-11-23T08:00:00Z', realtime_codec: 'aac_eld', codec_profile: 'auto',
  fallback_enabled: true, fallback_applied: false, buffer_ms_target: 40,
  active_stream: { stream_type: 'main_audio', audio_type: 'media', negotiated_format: 'PCM:0x8000',
    duplex: false, playing: true, recorder_ready: false },
  car_raw_formats: [{ stream_type: 'main_audio', audio_type: 'media', input: null, output: '0x8000' }],
  filtered_formats: [], issues: [],
  recent_events: [{ at: '2026-11-23T07:59:59Z', event: 'playing' }],
});
/* Runs one export where status succeeds and the negotiation endpoint answers with `reply`. */
async function exportWith(reply, prefs) {
  const out = [];
  const button = { disabled: false, addEventListener() {} };
  const message = { textContent: '' };
  const doc = { getElementById: (id) => id === 'downloadReport' ? button : message };
  const network = async (url) => {
    if (url === NEGOTIATION_URL) return reply();
    return url === '/api/v1/status' ? { ok: true, status: 200, text: async () => valid() }
      : { ok: false, status: 404, text: async () => '' };
  };
  await init(doc, network, (_doc, text) => out.push(JSON.parse(text)), () => now, prefs).exportReport();
  assert.equal(out.length, 1);
  assert.match(message.textContent, /Diagnostics report downloaded/);
  assert.equal(button.disabled, false);
  return out[0];
}
const ok = (body) => () => ({ ok: true, status: 200, text: async () => body });

test('export includes the validated audio negotiation payload unchanged', async () => {
  const report = await exportWith(ok(JSON.stringify(negotiation())));
  assert.deepEqual(report.audio_negotiation, negotiation());
  assert.equal(report.audio, null);
  assert.equal(report.audio_pipeline, null);
});

test('allow_log_export=false does not gate audio negotiation', async () => {
  const report = await exportWith(ok(JSON.stringify(negotiation())), { allowed: (name) => name !== 'log_export' });
  assert.deepEqual(report.audio_negotiation, negotiation());
  assert.equal(report.logs, null);
});

test('unavailable or invalid audio negotiation is null and the rest of the export survives', async () => {
  const replies = {
    '404': () => ({ ok: false, status: 404, text: async () => JSON.stringify(negotiation()) }),
    '503': () => ({ ok: false, status: 503, text: async () => JSON.stringify(negotiation()) }),
    'network error': () => { throw new TypeError('offline'); },
    'body read error': () => ({ ok: true, status: 200, text: async () => { throw new TypeError('reset'); } }),
    'invalid JSON': ok('{"schema_version":1,'),
    'oversized': ok(JSON.stringify(negotiation()) + ' '.repeat(8192)),
    'unknown field': ok(JSON.stringify({ ...negotiation(), private_note: 'SECRET' })),
    'future': ok(JSON.stringify({ ...negotiation(), sampled_at: '2026-11-23T09:00:00Z' })),
  };
  for (const [name, reply] of Object.entries(replies)) {
    shared.forget();
    const report = await exportWith(reply);
    assert.equal(report.audio_negotiation, null, name);
    assert.equal(report.status.engine, 'available', name);
    assert.doesNotMatch(JSON.stringify(report), /SECRET/, name);
  }
});

test('support export adds no browser storage or HTML sinks', () => {
  const source = fs.readFileSync(path.join(__dirname, 'support.js'), 'utf8');
  assert.doesNotMatch(source, /localStorage|sessionStorage|indexedDB|document\.cookie|innerHTML|outerHTML|insertAdjacentHTML|document\.write/);
});

const headunitPayload = (observedAt) => JSON.stringify({
  schema_version: 1, car_observed_at: observedAt,
  displays: [{ width_px: 1920, height_px: 720, max_fps: 60, input: {
    knob: true, low_fidelity_touch: false, high_fidelity_touch: true,
    touchpad: false, primary_input_device: 'touch_screen' } }],
  displays_truncated: false, hid_devices_count: 2, hid_devices_truncated: false,
  car_enabled: { alt_screen: true, hevc: true, view_areas: true,
    corner_masks: false, vehicle_state_protocol: false, session_management: false },
  phone_negotiated: null,
});
const exported = (headunit, at = now, generatedAt = at) =>
  makeReport({ status: null, system: null, headunit }, at, apis, generatedAt).headunit;

test('head-unit capabilities older than 60 s stay in the export, labelled stale', () => {
  const edge = exported(headunitPayload('2026-11-23T07:59:05Z'));
  assert.equal(edge.observed_age_ms, 60000);
  assert.equal(edge.stale, false);
  const old = exported(headunitPayload('2026-11-23T07:00:05Z'));
  assert.equal(old.observed_age_ms, 3600000);
  assert.equal(old.stale, true);
  assert.equal(old.source, 'current_response');
  assert.equal(old.observed_at, '2026-11-23T07:00:05Z');
  assert.equal(old.displays[0].width_px, 1920);
  assert.equal(old.car_enabled.hevc, true);
  assert.equal(old.displays_truncated, false);
  assert.equal(old.hid_devices_truncated, false);
});

test('future-dated head-unit observations are neither exported nor retained', () => {
  assert.equal(exported(headunitPayload('2026-11-23T09:00:00Z')), null);
  assert.equal(exported(null), null);
});

test('the last valid observation is retained when the endpoint is gone or invalid', () => {
  assert.equal(exported(headunitPayload('2026-11-23T08:00:00Z')).stale, false);
  for (const reply of [null, '{"uuid":"PRIVATE"}']) {
    const kept = exported(reply, now + 10000);
    assert.equal(kept.source, 'page_memory');
    assert.equal(kept.stale, true, 'a retained snapshot is never current');
    assert.equal(kept.observed_age_ms, 15000);
    assert.equal(kept.displays[0].height_px, 720);
    assert.doesNotMatch(JSON.stringify(kept), /PRIVATE|uuid/);
  }
});

test('retained age does not compare a 1970 device clock with the browser clock', () => {
  shared.remember('headunit', headunitPayload('1970-01-01T00:00:00Z'), 0, 2000, now);
  const kept = exported(null, now + 90000);
  assert.equal(kept.observed_age_ms, 92000);
  assert.equal(kept.stale, true);
});

test('every timestamped section is exported at any age and retained when its endpoint stops', () => {
  const deepTools = require('./deep-tools.js');
  const deviceFeatures = require('./device-features.js');
  const all = { status, diagnostics, deepTools, deviceFeatures };
  const at = '2026-11-23T07:00:05Z';
  const raw = {
    status: JSON.stringify({ ...JSON.parse(valid()), captured_at: at }),
    usb: JSON.stringify({ schema_version: 1, sampled_at: at, role: 'device', enumeration: 'configured',
      speed: 'high', vbus_present: true, advertised_ma: 500, resets: 0, disconnects: 0, protocol_errors: 0, last_failure: 'none' }),
    wifi: JSON.stringify({ schema_version: 1, sampled_at: at, state: 'connected', mode: 'ap', channel: 36,
      frequency_mhz: 5180, signal_dbm: null, client_count: 1, tx_retries: 0, disconnects: 0 }),
    logs: JSON.stringify({ schema_version: 1, sampled_at: at,
      catplay: { truncated: false, lines: ['ready'] }, dmesg: { truncated: false, lines: [] } }),
  };
  const first = makeReport(raw, now, all);
  const later = makeReport({}, now + 1000, all);
  for (const key of Object.keys(raw)) {
    assert.ok(first[key], key);
    assert.equal(first.freshness[key].stale, true, key);
    assert.equal(first.freshness[key].source, 'current_response', key);
    assert.deepEqual(later[key], first[key], key);
    assert.equal(later.freshness[key].source, 'page_memory', key);
    assert.equal(later.freshness[key].observed_age_ms, 3601000, key);
  }
  // Opting a section out also withholds the remembered copy.
  assert.equal(makeReport({}, now, all, now, ['logs']).logs, null);
});

test('a 403 during the export never falls back to the retained observation', async () => {
  await exportWith(ok(JSON.stringify(negotiation())));
  const denied = await exportWith(() => ({ ok: false, status: 403, text: async () => '' }));
  assert.equal(denied.audio_negotiation, null);
  assert.equal(denied.freshness.audio_negotiation, undefined);
  assert.equal(shared.retained('audio_negotiation'), null);
  assert.equal(denied.status.engine, 'available', 'other sections are unaffected');
  const later = await exportWith(() => { throw new TypeError('offline'); });
  assert.equal(later.audio_negotiation, null);
});

test('log validation preserves a bounded long IdentificationInformation line and rejects over-cap lines', () => {
  const stamp = '2026-11-23T08:00:00Z';
  const longLine = '[  5.000s INFO  iap2] IdentificationInformation { messages_sent_by_accessory: ' +
    Array.from({ length: 80 }, (_, i) => String(20995 + i)).join(', ') +
    ' }';
  assert.ok(new TextEncoder().encode(longLine).length > 512, 'fixture is longer than the old cap');
  assert.ok(new TextEncoder().encode(longLine).length <= 4096, 'fixture stays within the new cap');
  const payload = (line) => JSON.stringify({
    schema_version: 1,
    sampled_at: stamp,
    catplay: { truncated: false, lines: [line] },
    dmesg: { truncated: false, lines: ['[    5.123456] usb 1-1: USB disconnect, device number 2'] },
  });
  const parsed = validateLogs(payload(longLine), now, Infinity);
  assert.equal(parsed.catplay.lines[0], longLine);
  assert.equal(parsed.dmesg.lines[0], '[    5.123456] usb 1-1: USB disconnect, device number 2');
  assert.throws(() => validateLogs(payload('x'.repeat(4097)), now, Infinity));
});

test('turning allow_log_export off evicts retained logs', () => {
  let allowed = true;
  let changed;
  const prefs = { allowed: (name) => name !== 'log_export' || allowed, onChange: (fn) => { changed = fn; } };
  const doc = { getElementById: () => ({ addEventListener() {} }) };
  init(doc, async () => {}, () => {}, () => now, prefs);
  shared.remember('logs', '{}', now, now, now);
  changed();
  assert.notEqual(shared.retained('logs'), null);
  allowed = false;
  changed();
  assert.equal(shared.retained('logs'), null);
});
