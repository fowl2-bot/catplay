/* CatPlay status v1: dependency-free, read-only, offline dashboard consumer.
 * No network requests, persistence, dynamic HTML or runtime control channels. */
(function (root) {
  'use strict';
  const MAX_INPUT = 16384;
  const FRESH_MS = 60000;
  const states = {
    availability: ['unknown', 'available', 'unavailable'],
    link: ['unknown', 'unavailable', 'disconnected', 'connecting', 'paired', 'connected'],
    display: ['unknown', 'unsupported', 'inactive', 'offered', 'negotiated', 'active'],
    origin: [null, 'engine', 'firmware', 'usb', 'phone', 'bluetooth', 'wifi', 'display', 'platform'],
  };
  const required = {
    root: ['schema_version', 'captured_at', 'source', 'revisions', 'links', 'displays', 'platform', 'acceptance', 'last_error'],
    source: ['availability', 'last_transition_at'],
    revisions: ['engine', 'firmware'],
    links: ['car_usb', 'phone_session', 'bluetooth', 'wifi'],
    displays: ['main', 'alternate', 'negotiated'],
    negotiated: ['width_px', 'height_px', 'max_fps', 'dpi'],
    platform: ['board_id', 'soc', 'radio', 'ram_bytes'],
    acceptance: ['target_artifacts_verified', 'root_medium_verified', 'recovery_verified'],
    last_error: ['code', 'origin'],
  };
  function invalid() { throw new Error('Invalid or unsupported CatPlay status-v1 snapshot'); }
  function shape(value, keys) {
    if (value === null || typeof value !== 'object' || Array.isArray(value)) invalid();
    const found = Object.keys(value);
    if (found.length !== keys.length || found.some((key) => !keys.includes(key))) invalid();
  }
  function inSet(value, values) { if (!values.includes(value)) invalid(); }
  function identifier(value) {
    if (value !== null && (typeof value !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(value))) invalid();
  }
  function integerOrNull(value, maximum) {
    if (value !== null && (!Number.isSafeInteger(value) || value < 1 || value > maximum)) invalid();
  }
  function dateTime(value) {
    if (typeof value !== 'string' || value.length > 35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(value)) invalid();
    const ms = Date.parse(value);
    if (!Number.isFinite(ms)) invalid();
    const [, year, month, day] = /^(\d{4})-(\d\d)-(\d\d)/.exec(value);
    const y = Number(year), m = Number(month), d = Number(day);
    if (y < 1 || m < 1 || m > 12 || d < 1 || d > new Date(Date.UTC(y, m, 0)).getUTCDate()) invalid();
    return ms;
  }
  function validateSnapshot(input) {
    if (typeof input !== 'string' || input.length > MAX_INPUT) invalid();
    let data;
    try { data = JSON.parse(input); } catch (_) { invalid(); }
    shape(data, required.root);
    if (data.schema_version !== 1) invalid();
    dateTime(data.captured_at);
    shape(data.source, required.source);
    inSet(data.source.availability, states.availability);
    if (data.source.last_transition_at !== null) dateTime(data.source.last_transition_at);
    shape(data.revisions, required.revisions);
    for (const value of Object.values(data.revisions)) identifier(value);
    shape(data.links, required.links);
    for (const value of Object.values(data.links)) inSet(value, states.link);
    shape(data.displays, required.displays);
    inSet(data.displays.main, states.display);
    inSet(data.displays.alternate, states.display);
    shape(data.displays.negotiated, required.negotiated);
    integerOrNull(data.displays.negotiated.width_px, 16384);
    integerOrNull(data.displays.negotiated.height_px, 16384);
    integerOrNull(data.displays.negotiated.max_fps, 240);
    integerOrNull(data.displays.negotiated.dpi, 2000);
    shape(data.platform, required.platform);
    for (const key of ['board_id', 'soc', 'radio']) identifier(data.platform[key]);
    integerOrNull(data.platform.ram_bytes, 1099511627776);
    shape(data.acceptance, required.acceptance);
    for (const value of Object.values(data.acceptance)) if (value !== null && typeof value !== 'boolean') invalid();
    shape(data.last_error, required.last_error);
    if (data.last_error.code !== null &&
        (typeof data.last_error.code !== 'string' || !/^[A-Z][A-Z0-9_]{0,31}$/.test(data.last_error.code))) invalid();
    inSet(data.last_error.origin, states.origin);
    return data;
  }
  function stateLabel(value) {
    if (value === null) return 'Unknown';
    if (typeof value === 'boolean') return value ? 'Verified' : 'Not verified';
    return String(value).replace(/_/g, ' ').replace(/\b\w/g, (c) => c.toUpperCase());
  }
  function health(value) {
    if (value === 'connected' || value === 'active' || value === 'available' || value === true) return 'good';
    if (value === 'connecting' || value === 'paired' || value === 'negotiated' || value === 'offered') return 'pending';
    if (value === 'unavailable' || value === 'disconnected' || value === false) return 'muted';
    return 'unknown';
  }
  function buildModel(data, now = Date.now()) {
    const captured = dateTime(data.captured_at);
    const ageMs = now - captured;
    const freshness = ageMs < -5000 ? 'clock_mismatch' : ageMs > FRESH_MS ? 'stale' : 'fresh';
    const d = data.displays.negotiated;
    return {
      freshness,
      ageSeconds: Math.max(0, Math.floor(ageMs / 1000)),
      capturedAt: data.captured_at,
      source: data.source,
      sections: [
        ['Links', [['Car USB session', data.links.car_usb], ['Phone session', data.links.phone_session], ['Bluetooth', data.links.bluetooth], ['Wi-Fi', data.links.wifi]]],
        ['Displays', [['Main screen', data.displays.main], ['Alternate screen', data.displays.alternate], ['Resolution', d.width_px && d.height_px ? `${d.width_px} × ${d.height_px}` : null], ['Maximum FPS', d.max_fps], ['DPI', d.dpi]]],
        ['Revisions', [['Engine', data.revisions.engine], ['Firmware', data.revisions.firmware]]],
        ['Platform', [['Board', data.platform.board_id], ['SoC', data.platform.soc], ['Radio', data.platform.radio], ['RAM (bytes)', data.platform.ram_bytes]]],
        ['Acceptance', [['Target artifacts', data.acceptance.target_artifacts_verified], ['Root medium', data.acceptance.root_medium_verified], ['Recovery', data.acceptance.recovery_verified]]],
        ['Latest error', [['Code', data.last_error.code], ['Origin', data.last_error.origin]]],
      ],
    };
  }
  function render(data, doc, now = Date.now()) {
    const model = buildModel(data, now);
    const put = (id, text) => { doc.getElementById(id).textContent = text; };
    put('availability', stateLabel(model.source.availability));
    put('freshness', stateLabel(model.freshness));
    put('age', model.freshness === 'clock_mismatch' ? 'Snapshot timestamp is ahead of this clock' : `${model.ageSeconds}s since capture`);
    put('captured', model.capturedAt);
    put('transition', model.source.last_transition_at || 'Unknown');
    const area = doc.getElementById('panels');
    area.replaceChildren();
    for (const [title, rows] of model.sections) {
      const panel = doc.createElement('section');
      panel.className = 'panel';
      const heading = doc.createElement('h2');
      heading.textContent = title;
      panel.append(heading);
      for (const [label, value] of rows) {
        const row = doc.createElement('div');
        row.className = 'metric';
        const name = doc.createElement('span');
        name.className = 'metric-label';
        name.textContent = label;
        const v = doc.createElement('span');
        v.className = `value ${health(value)}`;
        v.textContent = value === null ? 'Unknown' : stateLabel(value);
        row.append(name, v);
        panel.append(row);
      }
      area.append(panel);
    }
    doc.getElementById('report').hidden = false;
    return model;
  }
  function init(doc) {
    let current = null;
    const errors = doc.getElementById('error');
    const clear = () => { current = null; doc.getElementById('report').hidden = true; };
    const handle = (raw) => {
      try {
        current = validateSnapshot(raw);
        errors.textContent = '';
        render(current, doc);
      } catch (_) {
        clear();
        // Never reflect raw input, arbitrary JSON keys or parser stack traces.
        errors.textContent = 'Invalid snapshot. Select a CatPlay status-v1 JSON file.';
      }
    };
    doc.getElementById('loadPaste').addEventListener('click', () => handle(doc.getElementById('jsonInput').value));
    doc.getElementById('snapshotFile').addEventListener('change', async (event) => {
      const file = event.target.files && event.target.files[0];
      if (!file) return;
      if (file.size > MAX_INPUT) { clear(); errors.textContent = 'Snapshot exceeds the 16 KiB offline input limit.'; return; }
      try { handle(await file.text()); }
      catch (_) { clear(); errors.textContent = 'Cannot read that local JSON file.'; }
    });
    return root.setInterval(() => { if (current) render(current, doc); }, 15000);
  }
  const api = { validateSnapshot, buildModel, render, init, MAX_INPUT, FRESH_MS };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  // The live admin page reuses this redacted-status consumer; only the offline
  // viewer has file/paste controls and should start its offline input listeners.
  root.CatPlayStatus = api;
  if (typeof document !== 'undefined' && document.getElementById('loadPaste')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
