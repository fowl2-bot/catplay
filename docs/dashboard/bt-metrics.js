/* Optional read-only Bluetooth backend metrics comparison. Fetches the
 * same-origin GET /api/v1/diagnostics/bt-metrics summary, validates the
 * bounded response and renders bluez vs kernel numeric values through
 * textContent only. No storage, cookies, console logging, writes or HTML
 * sinks. A 403 refusal evicts the panel and retained page-memory snapshot. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember, forget } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL = '/api/v1/diagnostics/bt-metrics';
  const KEY = 'bt_metrics';
  const LABEL = 'Bluetooth metrics';
  const MAX_RESPONSE = 4096;
  const MAX_AGE = 60000;
  const POLL_MS = 15000;
  const TIMEOUT_MS = 4000;
  const TOP_KEYS = ['schema_version', 'sampled_at', 'backends'];
  const BACKENDS = ['bluez', 'kernel'];
  const COUNTERS = [
    ['connect_attempts', 'Connect attempts'],
    ['connect_successes', 'Connect successes'],
    ['connect_failures', 'Connect failures'],
    ['reconnect_attempts', 'Reconnect attempts'],
    ['reconnect_successes', 'Reconnect successes'],
    ['reconnect_failures', 'Reconnect failures'],
    ['pairing_attempts', 'Pairing attempts'],
    ['pairing_successes', 'Pairing successes'],
    ['pairing_failures', 'Pairing failures'],
    ['unexpected_drops', 'Unexpected drops'],
  ];
  const LATENCIES = [
    ['connect_latency_ms', 'Connect latency'],
    ['pairing_latency_ms', 'Pairing latency'],
    ['time_to_carplay_ms', 'Time to CarPlay latency'],
  ];
  const LATENCY_FIELDS = [
    ['min_ms', 'min'],
    ['average_ms', 'avg'],
    ['max_ms', 'max'],
    ['last_ms', 'last'],
  ];
  const LATENCY_KEYS = ['count', 'min_ms', 'max_ms', 'sum_ms', 'average_ms', 'last_ms'];
  const BACKEND_KEYS = [
    'backend', ...COUNTERS.map(([key]) => key),
    ...LATENCIES.map(([key]) => key),
  ];
  const encoder = new TextEncoder();
  const utf8Length = (s) => encoder.encode(s).length;
  const fail = () => { throw new Error('Invalid Bluetooth metrics payload'); };
  function shape(obj, keys) {
    if (!obj || typeof obj !== 'object' || Array.isArray(obj) ||
        Object.keys(obj).length !== keys.length || keys.some((key) => !Object.hasOwn(obj, key))) fail();
  }
  function timestamp(value) {
    if (typeof value !== 'string' || value.length > 35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(value)) fail();
    const ms = Date.parse(value);
    const [year, month, day] = value.slice(0, 10).split('-').map(Number);
    if (!Number.isFinite(ms) || year < 1970 || year > 2200 || month < 1 || month > 12 ||
        day < 1 || day > new Date(Date.UTC(year, month, 0)).getUTCDate()) fail();
    return ms;
  }
  function counter(value) {
    if (!Number.isSafeInteger(value) || value < 0) fail();
  }
  function validateLatency(summary) {
    shape(summary, LATENCY_KEYS);
    counter(summary.count);
    counter(summary.sum_ms);
    for (const key of ['min_ms', 'max_ms', 'last_ms']) {
      if (summary[key] !== null) counter(summary[key]);
    }
    if (summary.average_ms !== null &&
        (typeof summary.average_ms !== 'number' || !Number.isFinite(summary.average_ms) ||
         summary.average_ms < 0)) fail();
    if (summary.count === 0) {
      if (summary.sum_ms !== 0 || summary.min_ms !== null || summary.max_ms !== null ||
          summary.average_ms !== null || summary.last_ms !== null) fail();
      return;
    }
    if (summary.min_ms === null || summary.max_ms === null || summary.last_ms === null ||
        summary.average_ms === null) fail();
    if (summary.min_ms > summary.max_ms || summary.min_ms > summary.last_ms ||
        summary.last_ms > summary.max_ms) fail();
  }
  function validate(raw) {
    if (typeof raw !== 'string' || utf8Length(raw) > MAX_RESPONSE) fail();
    let d;
    try { d = JSON.parse(raw); } catch { fail(); }
    shape(d, TOP_KEYS);
    if (d.schema_version !== 1) fail();
    timestamp(d.sampled_at);
    if (!Array.isArray(d.backends) || d.backends.length !== 2) fail();
    for (let i = 0; i < BACKENDS.length; i++) {
      const backend = d.backends[i];
      shape(backend, BACKEND_KEYS);
      if (backend.backend !== BACKENDS[i]) fail();
      for (const [key] of COUNTERS) counter(backend[key]);
      for (const [key] of LATENCIES) validateLatency(backend[key]);
    }
    return d;
  }
  async function readBounded(response) {
    const length = response.headers?.get?.('content-length');
    if (length !== null && length !== undefined &&
        (!/^(0|[1-9][0-9]*)$/.test(length) || Number(length) > MAX_RESPONSE)) fail();
    const reader = response.body?.getReader?.();
    if (!reader) {
      const text = await response.text();
      if (utf8Length(text) > MAX_RESPONSE) fail();
      return text;
    }
    const chunks = [];
    let bytes = 0;
    try {
      while (true) {
        const part = await reader.read();
        if (part.done) break;
        if (!(part.value instanceof Uint8Array)) fail();
        bytes += part.value.byteLength;
        if (bytes > MAX_RESPONSE) {
          try { await reader.cancel(); } catch { /* best effort */ }
          fail();
        }
        chunks.push(part.value);
      }
    } finally { reader.releaseLock?.(); }
    const data = new Uint8Array(bytes);
    let offset = 0;
    for (const chunk of chunks) { data.set(chunk, offset); offset += chunk.length; }
    try { return new TextDecoder('utf-8', { fatal: true }).decode(data); } catch { fail(); }
  }
  function create(doc, tag, text, className) {
    const el = doc.createElement(tag);
    if (text !== undefined) el.textContent = text;
    if (className) el.className = className;
    return el;
  }
  function format(value) {
    if (value === null || value === undefined) return 'Unknown';
    return String(value);
  }
  function table(doc, headers, rows, label) {
    const element = doc.createElement('table');
    element.className = 'diagnostic-table';
    element.setAttribute('aria-label', label);
    const head = doc.createElement('thead');
    const headRow = doc.createElement('tr');
    for (const heading of headers) {
      const cell = doc.createElement('th');
      cell.textContent = heading;
      headRow.append(cell);
    }
    head.append(headRow);
    const body = doc.createElement('tbody');
    for (const row of rows) {
      const tr = doc.createElement('tr');
      for (const value of row) {
        const td = doc.createElement('td');
        td.textContent = String(value);
        tr.append(td);
      }
      body.append(tr);
    }
    element.append(head, body);
    return element;
  }
  function render(d, doc) {
    const area = doc.getElementById('btMetrics');
    area.replaceChildren();
    const byBackend = new Map(d.backends.map((backend) => [backend.backend, backend]));
    const bluez = byBackend.get('bluez');
    const kernel = byBackend.get('kernel');
    const rows = [];
    for (const [key, label] of COUNTERS) {
      rows.push([label, format(bluez[key]), format(kernel[key])]);
    }
    for (const [latencyKey, label] of LATENCIES) {
      for (const [field, fieldLabel] of LATENCY_FIELDS) {
        rows.push([
          `${label} ${fieldLabel} (ms)`,
          format(bluez[latencyKey][field]),
          format(kernel[latencyKey][field]),
        ]);
      }
    }
    area.append(table(doc, ['Metric', 'bluez', 'kernel'], rows, 'Bluetooth metrics by backend'));
  }
  function init(doc, transport = root.fetch, clocks = root) {
    const area = doc.getElementById('btMetrics');
    const message = doc.getElementById('btMetricsMessage');
    const clock = typeof clocks.now === 'function' ? () => clocks.now() : () => Date.now();
    const timerApi = {
      setTimeout: (fn, ms) => (typeof clocks.setTimeout === 'function' ? clocks.setTimeout(fn, ms) : setTimeout(fn, ms)),
      clearTimeout: (id) => (typeof clocks.clearTimeout === 'function' ? clocks.clearTimeout(id) : clearTimeout(id)),
    };
    let active = null;
    let stopped = false;
    const observed = 'Bluetooth metrics live.';
    const held = holder(clock, timerApi, MAX_AGE, (stale) => {
      flag(area, stale);
      message.textContent = stale ?? observed;
    });
    function clearSurface() {
      area.replaceChildren();
      flag(area, null);
    }
    function clearAndForget(text) {
      held.reset();
      forget(KEY);
      clearSurface();
      message.textContent = text;
    }
    function failed(error, aborted) {
      if (stopped) return;
      if (error?.httpStatus === 403) {
        clearAndForget(unavailable(LABEL, error));
        return;
      }
      if (error?.httpStatus === 503) {
        clearAndForget('Bluetooth metrics unavailable.');
        return;
      }
      if (error?.httpStatus === 404) {
        clearAndForget(unavailable(LABEL, error));
        return;
      }
      const text = aborted
        ? (doc.hidden === true ? 'Bluetooth metrics paused while the tab is not visible.' : 'Bluetooth metrics unavailable. Request timed out.')
        : unavailable(LABEL, error);
      if (!held.mark(text)) {
        held.reset();
        forget(KEY);
        clearSurface();
        message.textContent = text;
      }
    }
    async function refresh() {
      if (active || stopped) return;
      const controller = new AbortController();
      const request = { controller, timeout: null };
      active = request;
      const current = () => active === request;
      try {
        request.timeout = timerApi.setTimeout(() => {
          controller.abort();
          if (!current()) return;
          active = null;
          failed(Object.assign(new Error('Timed out'), { name: 'AbortError' }), true);
        }, TIMEOUT_MS);
        const response = await transport(URL, {
          method: 'GET', redirect: 'error', cache: 'no-store', credentials: 'same-origin', signal: controller.signal,
        });
        if (!current() || controller.signal.aborted || stopped) return;
        requireOk(response, KEY);
        const raw = await readBounded(response);
        if (!current() || controller.signal.aborted || stopped) return;
        const d = validate(raw);
        const sampledAt = timestamp(d.sampled_at);
        const now = responseNow(response, clock);
        requireFresh(sampledAt, now, Infinity);
        remember(KEY, raw, sampledAt, now, clock());
        render(d, doc);
        held.live(sampledAt, now);
      } catch (error) {
        if (!current()) return;
        failed(error, controller.signal.aborted);
      } finally {
        timerApi.clearTimeout(request.timeout);
        if (current()) active = null;
      }
    }
    doc.getElementById('reloadBtMetrics').addEventListener('click', () => { void refresh(); });
    if (typeof doc.addEventListener === 'function') doc.addEventListener('visibilitychange', () => {
      if (doc.hidden === true) {
        if (active) {
          const request = active;
          active = null;
          timerApi.clearTimeout(request.timeout);
          request.controller.abort();
        }
        if (!held.mark('Bluetooth metrics paused while the tab is not visible.')) {
          clearSurface();
          message.textContent = 'Bluetooth metrics paused while the tab is not visible.';
        }
        return;
      }
      if (root.CatPlayPrefs?.isPaused?.() !== true) void refresh();
    });
    void refresh();
    const timer = (typeof clocks.setInterval === 'function' ? clocks : root).setInterval(() => {
      if (doc.hidden !== true && root.CatPlayPrefs?.isPaused?.() !== true) void refresh();
    }, POLL_MS);
    return {
      refresh,
      stop() {
        stopped = true;
        held.reset();
        if (active) {
          timerApi.clearTimeout(active.timeout);
          active.controller.abort();
          active = null;
        }
        (typeof clocks.clearInterval === 'function' ? clocks : root).clearInterval(timer);
      },
    };
  }
  const api = { URL, MAX_RESPONSE, validate, render, readBounded, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayBtMetrics = api;
  if (typeof document !== 'undefined' && document.getElementById('btMetrics')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
