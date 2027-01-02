/* Explicit client-side diagnostics export. This has no automatic network
 * activity, storage, backend write, or external upload. */
(function (root) {
  'use strict';
  const node = typeof module !== 'undefined' && module.exports;
  const { responseNow, remember, retained, forget } = node ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const MAX_BYTES = 16384;
  const MAX_LOG_BYTES = 1024 * 1024;
  const MAX_LOG_LINES = 1024;
  const MAX_LOG_LINE = 4096;
  function moduleApi(file, name) {
    // Bundled builds wrap each file in a CommonJS shim, so prefer the
    // browser global when present; Node tests fall back to require().
    if (root[name]) return root[name];
    if (typeof module !== 'undefined' && module.exports) {
      try { return require(file); } catch { return null; }
    }
    return root[name] || null;
  }
  const REQUESTS = [
    ['status', '/api/v1/status', MAX_BYTES],
    ['system', '/api/v1/diagnostics/system', MAX_BYTES],
    ['headunit', '/api/v1/diagnostics/headunit', MAX_BYTES],
    ['audio', '/api/v1/diagnostics/audio', MAX_BYTES],
    ['audio_pipeline', '/api/v1/diagnostics/audio/pipeline', MAX_BYTES],
    ['audio_negotiation', '/api/v1/diagnostics/audio/negotiation', 8192],
    ['usb', '/api/v1/diagnostics/usb', MAX_BYTES],
    ['health', '/api/v1/diagnostics/health', MAX_BYTES],
    ['recovery', '/api/v1/diagnostics/recovery', MAX_BYTES],
    ['phones', '/api/v1/phones', MAX_BYTES],
    ['wifi', '/api/v1/diagnostics/wifi', MAX_BYTES],
    ['firmware', '/api/v1/firmware', MAX_BYTES],
    ['events', '/api/v1/events', MAX_BYTES],
    ['logs', '/api/v1/diagnostics/logs', MAX_LOG_BYTES],
    ['actions', '/api/v1/actions', 2048],
  ];
  const fail = () => { throw new Error('Invalid diagnostics response'); };
  function parse(raw) {
    if (typeof raw !== 'string' || new TextEncoder().encode(raw).length > MAX_LOG_BYTES) fail();
    try { return JSON.parse(raw); } catch { fail(); }
  }
  function shape(value, keys) {
    if (!value || typeof value !== 'object' || Array.isArray(value) ||
        Object.keys(value).length !== keys.length || keys.some((key) => !Object.hasOwn(value, key))) fail();
  }
  function timestamp(value, now, maxAge = 60000) {
    if (typeof value !== 'string' || value.length > 35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(value)) fail();
    const at = Date.parse(value);
    const age = now - at;
    if (!Number.isFinite(at) || age < -5000 || age > maxAge) fail();
    return at;
  }
  function validateLogs(raw, now, maxAge = 60000) {
    const d = parse(raw);
    shape(d, ['schema_version', 'sampled_at', 'catplay', 'dmesg']);
    if (d.schema_version !== 1) fail();
    timestamp(d.sampled_at, now, maxAge);
    for (const name of ['catplay', 'dmesg']) {
      const stream = d[name];
      shape(stream, ['truncated', 'lines']);
      if (typeof stream.truncated !== 'boolean' || !Array.isArray(stream.lines) ||
          stream.lines.length > MAX_LOG_LINES) fail();
      for (const line of stream.lines) {
        if (typeof line !== 'string' || new TextEncoder().encode(line).length > MAX_LOG_LINE ||
            !/^[\t\x20-\x7e]*$/.test(line)) fail();
      }
    }
    return { sampled_at: d.sampled_at, catplay: d.catplay, dmesg: d.dmesg };
  }
  function makeReport(raw, now = Date.now(), apis = null, generatedAt = now, skipped = []) {
    const statusApi = apis?.status || moduleApi('./viewer.js', 'CatPlayStatus');
    const diagnostics = apis?.diagnostics || moduleApi('./diagnostics.js', 'CatPlayDiagnostics');
    const deep = apis?.deepTools || moduleApi('./deep-tools.js', 'CatPlayDeepTools');
    const features = apis?.deviceFeatures || moduleApi('./device-features.js', 'CatPlayDeviceFeatures');
    const pipeline = apis?.audioPipeline || moduleApi('./audio-pipeline.js', 'CatPlayAudioPipeline');
    const negotiation = apis?.audioNegotiation || moduleApi('./audio-negotiation.js', 'CatPlayAudioNegotiation');
    const events = apis?.deviceEvents || moduleApi('./device-events.js', 'CatPlayEventFeed');
    const actions = apis?.quickActions || moduleApi('./quick-actions.js', 'CatPlayQuickActions');
    const report = {
      report_version: 1,
      generated_at: new Date(generatedAt).toISOString(),
      description: 'User-initiated CatPlay device diagnostics. Sections may be earlier observations: check freshness.<section>.stale. Missing sections had no valid observation.',
      status: null, system: null, headunit: null, audio: null, audio_pipeline: null,
      audio_negotiation: null,
      usb: null, health: null, recovery: null, phones: null, wifi: null,
      firmware: null, events: null, logs: null, actions: null,
      freshness: {},
    };
    /* Last valid observation at any age: this response, else page memory. Each
     * is labelled in report.freshness. Future-dated data is rejected. */
    const observe = (key, read, project = (d) => d, maxAge = 60000) => {
      if (skipped.includes(key)) return;
      const attempt = (text, at) => {
        const d = read(text, at);
        const observedAt = d.sampled_at ?? d.captured_at ?? d.car_observed_at;
        const ageMs = at - Date.parse(observedAt);
        if (!Number.isFinite(ageMs) || ageMs < -5000) fail();
        return { d, observedAt, ageMs: Math.max(0, ageMs) };
      };
      let found = null;
      let source = 'current_response';
      try {
        found = attempt(raw[key], now);
        remember(key, raw[key], Date.parse(found.observedAt), now, generatedAt);
      } catch { /* Unavailable or invalid responses are never exported raw. */ }
      if (!found) {
        try {
          const kept = retained(key, generatedAt);
          if (!kept) return;
          // Validate against the observation's own time, then apply its age.
          const parsed = JSON.parse(kept.raw);
          const own = Date.parse(parsed.sampled_at ?? parsed.captured_at ?? parsed.car_observed_at);
          found = { ...attempt(kept.raw, own), ageMs: kept.ageMs };
          source = 'page_memory';
        } catch { return; }
      }
      try {
        report[key] = project(found.d);
        report.freshness[key] = {
          observed_at: found.observedAt,
          observed_age_ms: Math.round(found.ageMs),
          stale: source !== 'current_response' || found.ageMs > maxAge,
          source,
        };
      } catch { report[key] = null; }
    };
    observe('status', (v) => statusApi.validateSnapshot(v), (d) => ({
      captured_at: d.captured_at,
      engine: d.source.availability,
      links: { car_usb: d.links.car_usb, phone_session: d.links.phone_session, bluetooth: d.links.bluetooth, wifi: d.links.wifi },
      display: { main: d.displays.main, alternate: d.displays.alternate,
        width_px: d.displays.negotiated.width_px, height_px: d.displays.negotiated.height_px,
        max_fps: d.displays.negotiated.max_fps },
      last_error: { code: d.last_error.code, origin: d.last_error.origin },
    }));
    observe('system', (v) => diagnostics.validateSystem(v), (d) => ({
      sampled_at: d.sampled_at,
      mem_total_bytes: d.mem_total_bytes,
      mem_available_bytes: d.mem_available_bytes,
      process_rss_bytes: d.process_rss_bytes,
      uptime_seconds: d.uptime_seconds,
      load_1: d.load_1, load_5: d.load_5, load_15: d.load_15,
    }));
    observe('headunit', (v) => diagnostics.validateHeadunit(v), (d) => ({
      observed_at: d.car_observed_at,
      hid_devices_count: d.hid_devices_count,
      hid_devices_truncated: d.hid_devices_truncated,
      displays_count: d.displays.length,
      displays_truncated: d.displays_truncated,
      displays: d.displays,
      car_enabled: { ...d.car_enabled },
      phone_negotiated: d.phone_negotiated === null ? null : { ...d.phone_negotiated },
    }));
    observe('audio', (v) => deep.validateAudio(v));
    observe('audio_pipeline', (v, at) => pipeline.validate(v, at, Infinity), undefined, 10000);
    observe('audio_negotiation', (v, at) => negotiation.validate(v, at, Infinity));
    observe('usb', (v) => deep.validateUsb(v));
    observe('health', (v) => deep.validateHealth(v));
    observe('recovery', (v) => deep.validateRecovery(v));
    observe('phones', (v) => deep.validatePhones(v));
    observe('wifi', (v) => features.validateWifi(v));
    observe('firmware', (v) => features.validateFirmware(v));
    observe('logs', (v, at) => validateLogs(v, at, Infinity),
      (d) => ({ sampled_at: d.sampled_at, catplay: d.catplay, dmesg: d.dmesg }));
    // Head-unit consumers read the labels inline as well.
    if (report.headunit) {
      const { observed_age_ms, stale, source } = report.freshness.headunit;
      Object.assign(report.headunit, { observed_age_ms, stale, source });
    }
    const include = (key, fn) => {
      if (raw[key] === null || raw[key] === undefined) return;
      try { report[key] = fn(raw[key]); } catch { report[key] = null; }
    };
    include('events', (v) => events.validate(v));
    include('actions', (v) => actions.validate(v));
    return report;
  }
  async function get(url, transport, clock, maxBytes = MAX_BYTES) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 4000);
    try {
      const response = await transport(url, {
        method: 'GET', credentials: 'same-origin', redirect: 'error', cache: 'no-store', signal: controller.signal,
      });
      if (response.status === 403) return { denied: true };
      if (!response.ok) return null;
      const text = await response.text();
      if (new TextEncoder().encode(text).length > maxBytes) return null;
      return { raw: text, now: responseNow(response, clock) };
    } catch { return null; }
    finally { clearTimeout(timeout); }
  }
  function download(doc, text, name) {
    const blob = new Blob([text], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    try {
      const link = doc.createElement('a');
      link.href = url;
      link.download = name;
      link.hidden = true;
      doc.body.append(link);
      link.click();
      link.remove();
    } finally { setTimeout(() => URL.revokeObjectURL(url), 2000); }
  }
  function init(doc, transport = root.fetch, deliver = download, clock = Date.now, prefs = root.CatPlayPrefs) {
    const button = doc.getElementById('downloadReport');
    const message = doc.getElementById('supportMessage');
    let pending = false;
    const logsOff = () => prefs?.allowed?.('log_export') === false;
    const actionsOff = () => prefs?.allowed?.('quick_actions') === false;
    // Turning log export off also drops the logs already held in page memory.
    const dropLogs = () => { if (logsOff()) forget('logs'); };
    const idle = () => (logsOff()
      ? 'Downloads a JSON diagnostics report without device logs (allow_log_export is off). It is not admin authentication.'
      : 'Downloads a JSON diagnostics report, only when selected.');
    // allow_log_export limits only /api/v1/diagnostics/logs; the rest of the report stays available.
    prefs?.onChange?.(() => {
      dropLogs();
      if (!pending) message.textContent = idle();
    });
    async function exportReport() {
      if (pending) return;
      pending = true;
      button.disabled = true;
      message.textContent = 'Gathering available diagnostics…';
      let skip;
      try {
        skip = (name) => (name === 'logs' && logsOff()) || (name === 'actions' && actionsOff());
        const results = await Promise.all(REQUESTS.map(([name, url, max]) => (skip(name) ? Promise.resolve(null) : get(url, transport, clock, max))));
        const raw = {};
        const responses = [];
        const denied = new Set();
        results.forEach((result, index) => {
          const name = REQUESTS[index][0];
          raw[name] = result?.raw ?? null;
          if (result?.denied) {
            // A refusal: evict, and never fall back to an earlier observation.
            denied.add(name);
            forget(name);
          } else if (result) responses.push(result);
        });
        dropLogs();
        const wallNow = clock();
        const deviceNow = responses.length ? responses[0].now : wallNow;
        const report = makeReport(raw, deviceNow, null, wallNow, REQUESTS.map(([name]) => name).filter((name) => skip(name) || denied.has(name)));
        const json = JSON.stringify(report, null, 2) + '\n';
        const date = new Date(wallNow).toISOString().slice(0, 10);
        deliver(doc, json, `catplay-support-${date}.json`);
        message.textContent = 'Diagnostics report downloaded. Review it before sharing.' + (logsOff() ? ' Device logs were left out because allow_log_export is off.' : '');
      } catch {
        message.textContent = 'Unable to export on this browser. No data was sent elsewhere.';
      } finally {
        pending = false;
        button.disabled = false;
      }
    }
    button.addEventListener('click', () => { void exportReport(); });
    dropLogs();
    message.textContent = idle();
    return { exportReport };
  }
  const api = { makeReport, validateLogs, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlaySupport = api;
  if (typeof document !== 'undefined' && document.getElementById('downloadReport')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
