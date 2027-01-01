/* Optional same-origin diagnostics panels. No writes, raw log access, dynamic
 * HTML, credentials storage or shell commands. Missing firmware routes fail
 * closed as 'unavailable', never as fabricated measurements. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const SYSTEM_URL = '/api/v1/diagnostics/system';
  const HEADUNIT_URL = '/api/v1/diagnostics/headunit';
  const MAX_RESPONSE = 16384;
  const CAPABILITY_KEYS = [
    'alt_screen', 'hevc', 'view_areas', 'corner_masks',
    'vehicle_state_protocol', 'session_management',
  ];
  const SYSTEM_KEYS = [
    'schema_version', 'sampled_at', 'mem_total_bytes', 'mem_available_bytes',
    'swap_total_bytes', 'swap_free_bytes', 'process_rss_bytes',
    'process_rss_peak_bytes', 'uptime_seconds', 'load_1', 'load_5', 'load_15',
  ];
  const HEADUNIT_KEYS = [
    'schema_version', 'car_observed_at', 'displays', 'displays_truncated',
    'hid_devices_count', 'hid_devices_truncated', 'car_enabled', 'phone_negotiated',
  ];
  const DISPLAY_KEYS = ['width_px', 'height_px', 'max_fps', 'input'];
  const INPUT_KEYS = ['knob', 'low_fidelity_touch', 'high_fidelity_touch', 'touchpad', 'primary_input_device'];
  const fail = () => { throw new Error('Invalid diagnostics payload'); };
  const isBoolean = (v) => typeof v === 'boolean';
  function shape(obj, names) {
    if (!obj || Array.isArray(obj) || typeof obj !== 'object' ||
        Object.keys(obj).length !== names.length || Object.keys(obj).some((key) => !names.includes(key))) fail();
  }
  function timestamp(v) {
    if (typeof v !== 'string' || v.length > 35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(v)) fail();
    const ms = Date.parse(v);
    const [year, month, day] = v.slice(0, 10).split('-').map(Number);
    if (!Number.isFinite(ms) || year < 1 || month < 1 || month > 12 || day < 1 ||
        day > new Date(Date.UTC(year, month, 0)).getUTCDate()) fail();
    return ms;
  }
  function json(input) {
    if (typeof input !== 'string' || input.length > MAX_RESPONSE) fail();
    try { return JSON.parse(input); } catch { fail(); }
  }
  function optionalInteger(v, max) {
    if (v !== null && (!Number.isSafeInteger(v) || v < 0 || v > max)) fail();
  }
  function optionalNumber(v) {
    if (v !== null && (typeof v !== 'number' || !Number.isFinite(v) || v < 0 || v > 100000)) fail();
  }
  function validateSystem(input) {
    const d = json(input);
    shape(d, SYSTEM_KEYS);
    if (d.schema_version !== 1) fail();
    timestamp(d.sampled_at);
    for (const key of SYSTEM_KEYS.filter((x) => x.endsWith('_bytes'))) optionalInteger(d[key], 1099511627776);
    optionalInteger(d.uptime_seconds, 100000000000);
    for (const key of ['load_1', 'load_5', 'load_15']) optionalNumber(d[key]);
    return d;
  }
  function capabilities(x) {
    shape(x, CAPABILITY_KEYS);
    if (!Object.values(x).every(isBoolean)) fail();
  }
  function validateHeadunit(input) {
    const d = json(input);
    shape(d, HEADUNIT_KEYS);
    if (d.schema_version !== 1) fail();
    timestamp(d.car_observed_at);
    if (!Array.isArray(d.displays) || d.displays.length > 4 ||
        !isBoolean(d.displays_truncated) || !isBoolean(d.hid_devices_truncated)) fail();
    optionalInteger(d.hid_devices_count, 64);
    if (d.hid_devices_count === null) fail();
    capabilities(d.car_enabled);
    if (d.phone_negotiated !== null) capabilities(d.phone_negotiated);
    for (const display of d.displays) {
      shape(display, DISPLAY_KEYS);
      for (const [key, max] of [['width_px', 16384], ['height_px', 16384], ['max_fps', 240]]) {
        optionalInteger(display[key], max);
        if (display[key] === 0) fail();
      }
      shape(display.input, INPUT_KEYS);
      if (!['touch_screen', 'touchpad', 'knob', null].includes(display.input.primary_input_device)) fail();
      for (const key of INPUT_KEYS.filter((x) => x !== 'primary_input_device')) {
        if (!isBoolean(display.input[key])) fail();
      }
    }
    return d;
  }
  function addRow(doc, panel, name, value) {
    const row = doc.createElement('div');
    row.className = 'metric';
    const label = doc.createElement('span');
    label.className = 'metric-label';
    label.textContent = name;
    const data = doc.createElement('span');
    data.className = 'value';
    data.textContent = value === null || value === undefined ? 'Unknown' : String(value);
    row.append(label, data);
    panel.append(row);
  }
  function section(doc, area, title) {
    const panel = doc.createElement('section');
    panel.className = 'summary-item';
    const heading = doc.createElement('h3');
    heading.textContent = title;
    panel.append(heading);
    area.append(panel);
    return panel;
  }
  function bytes(n) {
    if (n === null) return 'Unknown';
    return n >= 1024 * 1024 ? `${(n / (1024 * 1024)).toFixed(1)} MiB` :
      n >= 1024 ? `${(n / 1024).toFixed(1)} KiB` : `${n} B`;
  }
  function label(key) { return key.replaceAll('_', ' ').replace(/\b\w/g, (c) => c.toUpperCase()); }
  function booleanLabel(v) { return v === null ? 'Not negotiated' : v ? 'Yes' : 'No'; }
  function renderSystem(d, doc) {
    const area = doc.getElementById('systemDiagnostics');
    area.replaceChildren();
    const memory = section(doc, area, 'Memory');
    for (const [key, name] of [
      ['mem_total_bytes', 'Total RAM'], ['mem_available_bytes', 'Available RAM'],
      ['swap_total_bytes', 'Swap total'], ['swap_free_bytes', 'Swap free'],
      ['process_rss_bytes', 'CatPlay resident'], ['process_rss_peak_bytes', 'CatPlay RSS peak'],
    ]) addRow(doc, memory, name, bytes(d[key]));
    // This is a snapshot of estimated system memory in use, not a capacity
    // forecast. Never draw a gauge from missing or inconsistent readings.
    if (d.mem_total_bytes > 0 && d.mem_available_bytes !== null && d.mem_available_bytes <= d.mem_total_bytes) {
      const used = 100 * (d.mem_total_bytes - d.mem_available_bytes) / d.mem_total_bytes;
      const gauge = doc.createElement('div');
      gauge.className = 'resource-gauge';
      const desc = doc.createElement('span');
      desc.textContent = `System memory in use · ${used.toFixed(0)}% (estimate)`;
      const bar = doc.createElement('progress');
      bar.max = 100;
      bar.value = used;
      bar.setAttribute('aria-label', 'Estimated system memory in use');
      gauge.append(desc, bar);
      memory.append(gauge);
    }
    const perf = section(doc, area, 'System');
    addRow(doc, perf, 'Uptime', d.uptime_seconds === null ? null : `${d.uptime_seconds}s`);
    for (const key of ['load_1', 'load_5', 'load_15']) {
      addRow(doc, perf, label(key).replace('Load ', 'Load average '), d[key] === null ? null : d[key].toFixed(2));
    }
    addRow(doc, perf, 'Sampled', d.sampled_at);
  }
  function renderHeadunit(d, doc) {
    const area = doc.getElementById('headunitDiagnostics');
    area.replaceChildren();
    const summary = section(doc, area, 'Head unit');
    addRow(doc, summary, 'Car info observed', d.car_observed_at);
    addRow(doc, summary, 'HID devices', `${d.hid_devices_count}${d.hid_devices_truncated ? '+' : ''}`);
    addRow(doc, summary, 'Displays', `${d.displays.length}${d.displays_truncated ? '+' : ''}`);
    const negotiated = section(doc, area, 'Controller features');
    const chips = doc.createElement('div');
    chips.className = 'capability-chips';
    for (const key of CAPABILITY_KEYS) {
      if (!d.car_enabled[key]) continue;
      const pill = doc.createElement('span');
      pill.className = 'capability-chip positive';
      pill.textContent = `${label(key)} offered by head unit`;
      chips.append(pill);
    }
    if (d.phone_negotiated === null) {
      const pill = doc.createElement('span');
      pill.className = 'capability-chip';
      pill.textContent = 'Phone-side negotiation unobserved';
      chips.append(pill);
    }
    for (const key of CAPABILITY_KEYS) {
      addRow(doc, negotiated, `${label(key)} — car`, booleanLabel(d.car_enabled[key]));
      addRow(doc, negotiated, `${label(key)} — phone`, d.phone_negotiated === null ? 'Not negotiated' : booleanLabel(d.phone_negotiated[key]));
    }
    negotiated.append(chips);
    for (const [i, display] of d.displays.entries()) {
      const panel = section(doc, area, `Display ${i + 1}`);
      addRow(doc, panel, 'Size', display.width_px !== null && display.height_px !== null ? `${display.width_px} × ${display.height_px}` : null);
      addRow(doc, panel, 'Max FPS', display.max_fps);
      addRow(doc, panel, 'Primary input', display.input.primary_input_device === null ? null : label(display.input.primary_input_device));
      for (const key of INPUT_KEYS.filter((x) => x !== 'primary_input_device')) addRow(doc, panel, label(key), booleanLabel(display.input[key]));
      if (display.width_px > 0 && display.height_px > 0) {
        const preview = doc.createElement('div');
        preview.className = 'display-preview';
        preview.setAttribute('style', `aspect-ratio:${display.width_px}/${display.height_px}`);
        preview.textContent = `${display.width_px} × ${display.height_px}${display.max_fps === null ? '' : ` · up to ${display.max_fps} FPS`}`;
        panel.append(preview);
      }
      const inputs = doc.createElement('div');
      inputs.className = 'capability-chips';
      for (const [key, title] of [['knob','Rotary knob'], ['low_fidelity_touch','Basic touch'], ['high_fidelity_touch','Precision touch'], ['touchpad','Touchpad']]) {
        if (!display.input[key]) continue;
        const pill = doc.createElement('span');
        pill.className = 'capability-chip positive';
        pill.textContent = title;
        inputs.append(pill);
      }
      panel.append(inputs);
    }
  }
  function init(doc, transport = root.fetch, clocks = root) {
    const msgSystem = doc.getElementById('systemDiagnosticsMessage');
    const msgHeadunit = doc.getElementById('headunitDiagnosticsMessage');
    const get = async (url, key) => {
      const controller = new AbortController();
      const timeout = setTimeout(() => controller.abort(), 4000);
      try {
        const response = await transport(url, {
          method: 'GET', redirect: 'error', cache: 'no-store', credentials: 'same-origin', signal: controller.signal,
        });
        requireOk(response, key);
        const text = await response.text();
        if (new TextEncoder().encode(text).length > MAX_RESPONSE) throw new Error('Oversized');
        return { raw: text, now: responseNow(response) };
      } finally { clearTimeout(timeout); }
    };
    const later = { setTimeout: (fn, ms) => setTimeout(fn, ms), clearTimeout: (id) => clearTimeout(id) };
    let lastSystem = null;
    const systemHeld = holder(Date.now, later, 60000, (stale) => {
      flag(doc.getElementById('systemDiagnostics'), stale);
      root.CatPlayDeepToolsSession?.system(lastSystem, stale !== null);
      msgSystem.textContent = stale ?? 'Live system measurements';
    });
    const headunitHeld = holder(Date.now, later, 60000, (stale) => {
      flag(doc.getElementById('headunitDiagnostics'), stale);
      msgHeadunit.textContent = stale ?? 'Head-unit capabilities from the current car session';
    });
    // A failed read keeps the last observation, marked stale. A 403 is a
    // refusal, so nothing earlier stays on screen.
    function failed(held, id, msg, error, text, clear) {
      if (error?.httpStatus !== 403 && held.mark(text)) return;
      held.reset();
      doc.getElementById(id).replaceChildren();
      clear?.();
      msg.textContent = text;
    }
    let busySystem = false;
    let busyHeadunit = false;
    async function system() {
      if (busySystem) return;
      busySystem = true;
      try {
        const { raw, now } = await get(SYSTEM_URL, 'system');
        const d = validateSystem(raw);
        const sampledAt = timestamp(d.sampled_at);
        requireFresh(sampledAt, now, Infinity);
        remember('system', raw, sampledAt, now);
        renderSystem(d, doc);
        lastSystem = d;
        systemHeld.live(sampledAt, now);
      } catch (error) {
        failed(systemHeld, 'systemDiagnostics', msgSystem, error, unavailable('System diagnostics', error),
          () => root.CatPlayDeepToolsSession?.system(null));
      } finally { busySystem = false; }
    }
    async function headunit() {
      if (busyHeadunit) return;
      busyHeadunit = true;
      try {
        const { raw, now } = await get(HEADUNIT_URL, 'headunit');
        const d = validateHeadunit(raw);
        const sampledAt = timestamp(d.car_observed_at);
        requireFresh(sampledAt, now, Infinity);
        remember('headunit', raw, sampledAt, now);
        renderHeadunit(d, doc);
        headunitHeld.live(sampledAt, now);
      } catch (error) {
        failed(headunitHeld, 'headunitDiagnostics', msgHeadunit, error,
          unavailable('Head-unit diagnostics', error, 'No current head-unit observation. Connect the head unit and refresh.'));
      } finally { busyHeadunit = false; }
    }
    doc.getElementById('reloadSystemDiagnostics').addEventListener('click', () => { void system(); });
    doc.getElementById('reloadHeadunitDiagnostics').addEventListener('click', () => { void headunit(); });
    void system();
    void headunit();
    const timer = clocks.setInterval(() => { if (doc.hidden !== true && root.CatPlayPrefs?.isPaused?.() !== true) { void system(); void headunit(); } }, 15000);
    return { system, headunit, stop() { clocks.clearInterval(timer); systemHeld.reset(); headunitHeld.reset(); } };
  }
  const api = { validateSystem, validateHeadunit, renderSystem, renderHeadunit, init, MAX_RESPONSE };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayDiagnostics = api;
  if (typeof document !== 'undefined' && document.getElementById('systemDiagnostics')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
