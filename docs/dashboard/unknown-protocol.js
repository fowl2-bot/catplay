/* Optional read-only unknown-protocol diagnostics. Fetches the same-origin
 * GET /api/v1/diagnostics/unknown-protocol metadata summary, validates the
 * bounded response and renders every value through textContent only. When
 * the opt-in raw capture object is present it is shown inside a collapsed
 * details section. No storage, cookies, console logging, writes or HTML
 * sinks. A 403 refusal evicts the panel and retained page-memory snapshot.
 *
 * Upstream contract: catplay-firmware PR #1052 (b64348af) provides the
 * GET /api/v1/diagnostics/unknown-protocol and /api/v1/diagnostics/bt-metrics
 * routes (including sampled_at). catplay status_export.rs (PR #1050,
 * 461f8606) strictly caps unknown-protocol-v1.json at 16 KiB
 * (MAX_UNKNOWN_PROTOCOL_BYTES): to_bounded_json drops trailing capture
 * entries while incrementing dropped_entries and setting truncated: true
 * (or omits capture entirely if it still cannot fit), so the body matches
 * this dashboard's 16 KiB MAX_RESPONSE read cap below. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember, forget } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL = '/api/v1/diagnostics/unknown-protocol';
  const KEY = 'unknown_protocol';
  const LABEL = 'Unknown-protocol diagnostics';
  const MAX_RESPONSE = 16 * 1024;
  const MAX_ENTRIES = 64;
  const MAX_CAPTURE_ENTRIES = 64;
  const MAX_KEY = 48;
  const MAX_CAPTURE_HEX = 2048;
  const MAX_AGE = 60000;
  const POLL_MS = 15000;
  const TIMEOUT_MS = 4000;
  const REQUIRED_KEYS = ['schema_version', 'sampled_at', 'entries', 'dropped_distinct', 'total_observations'];
  const ENTRY_KEYS = ['channel', 'kind', 'key', 'count'];
  const CAPTURE_KEYS = ['schema_version', 'enabled', 'entries', 'dropped_bytes', 'dropped_entries', 'truncated'];
  const CAPTURE_ENTRY_KEYS = [
    'channel', 'kind', 'key', 'count', 'redacted', 'byte_len', 'hex', 'truncated',
  ];
  const LABEL_PATTERN = /^[A-Za-z0-9_-]{1,48}$/;
  const KEY_PATTERN = /^[A-Za-z0-9_.-]{1,48}$/;
  const HEX_PATTERN = /^[0-9a-f]+$/;
  const encoder = new TextEncoder();
  const utf8Length = (s) => encoder.encode(s).length;
  const fail = () => { throw new Error('Invalid unknown-protocol payload'); };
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
  function label(value) {
    if (typeof value !== 'string' || value.length > MAX_KEY || !LABEL_PATTERN.test(value)) fail();
  }
  function key(value) {
    if (typeof value !== 'string' || value.length > MAX_KEY || !KEY_PATTERN.test(value)) fail();
  }
  function validateEntry(entry) {
    shape(entry, ENTRY_KEYS);
    label(entry.channel);
    label(entry.kind);
    key(entry.key);
    counter(entry.count);
  }
  function validateCaptureEntry(entry) {
    shape(entry, CAPTURE_ENTRY_KEYS);
    label(entry.channel);
    label(entry.kind);
    key(entry.key);
    counter(entry.count);
    if (typeof entry.redacted !== 'boolean' || typeof entry.truncated !== 'boolean') fail();
    counter(entry.byte_len);
    if (entry.hex !== null && typeof entry.hex !== 'string') fail();
    if (entry.redacted && entry.hex !== null) fail();
    if (entry.hex !== null) {
      if (entry.hex.length === 0 || entry.hex.length > MAX_CAPTURE_HEX ||
          entry.hex.length % 2 !== 0 || !HEX_PATTERN.test(entry.hex)) fail();
      if (entry.hex.length / 2 > entry.byte_len) fail();
    }
  }
  function validateCapture(capture) {
    shape(capture, CAPTURE_KEYS);
    if (capture.schema_version !== 1 ||
        typeof capture.enabled !== 'boolean' || typeof capture.truncated !== 'boolean') fail();
    counter(capture.dropped_bytes);
    counter(capture.dropped_entries);
    if (!Array.isArray(capture.entries) || capture.entries.length > MAX_CAPTURE_ENTRIES) fail();
    for (const entry of capture.entries) validateCaptureEntry(entry);
    if (!capture.enabled &&
        (capture.entries.length !== 0 || capture.dropped_bytes !== 0 ||
         capture.dropped_entries !== 0 || capture.truncated)) fail();
  }
  function validate(raw) {
    if (typeof raw !== 'string' || utf8Length(raw) > MAX_RESPONSE) fail();
    let d;
    try { d = JSON.parse(raw); } catch { fail(); }
    if (!d || typeof d !== 'object' || Array.isArray(d)) fail();
    const hasCapture = Object.hasOwn(d, 'capture');
    const keys = hasCapture ? [...REQUIRED_KEYS, 'capture'] : REQUIRED_KEYS;
    shape(d, keys);
    if (d.schema_version !== 1) fail();
    timestamp(d.sampled_at);
    if (!Array.isArray(d.entries) || d.entries.length > MAX_ENTRIES) fail();
    for (const entry of d.entries) validateEntry(entry);
    counter(d.dropped_distinct);
    counter(d.total_observations);
    if (hasCapture) validateCapture(d.capture);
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
  function table(doc, headers, rows, ariaLabel) {
    const element = doc.createElement('table');
    element.className = 'diagnostic-table';
    element.setAttribute('aria-label', ariaLabel);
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
  function captureHex(entry) {
    if (entry.hex !== null) return entry.hex;
    return entry.redacted ? 'Redacted' : 'None';
  }
  function renderCapture(doc, capture) {
    const details = doc.createElement('details');
    details.className = 'technical-details';
    const summary = doc.createElement('summary');
    summary.className = 'details-label';
    summary.textContent = 'Opt-in raw capture';
    const meta = doc.createElement('p');
    meta.className = 'micro';
    meta.textContent = `schema_version: ${capture.schema_version} · enabled: ${capture.enabled} · ` +
      `dropped_bytes: ${capture.dropped_bytes} · dropped_entries: ${capture.dropped_entries} · ` +
      `truncated: ${capture.truncated}`;
    const rows = capture.entries.map((entry) => [
      entry.channel, entry.kind, entry.key, entry.count,
      entry.redacted, entry.byte_len, captureHex(entry), entry.truncated,
    ]);
    details.append(summary, meta, table(doc,
      ['channel', 'kind', 'key', 'count', 'redacted', 'byte_len', 'hex', 'truncated'],
      rows, 'Unknown-protocol raw capture entries'));
    return details;
  }
  function render(d, doc) {
    const area = doc.getElementById('unknownProtocol');
    // Polling rebuilds the panel; keep an opened capture section open.
    const captureOpen = Array.from(area.children || []).some((child) => child.open === true);
    area.replaceChildren();
    const meta = doc.createElement('p');
    meta.className = 'micro';
    meta.textContent = `dropped_distinct: ${d.dropped_distinct} · total_observations: ${d.total_observations}`;
    const rows = d.entries.map((entry) => [entry.channel, entry.kind, entry.key, entry.count]);
    area.append(meta, table(doc, ['channel', 'kind', 'key', 'count'], rows,
      'Unknown-protocol observations'));
    if (d.entries.length === 0) {
      const empty = doc.createElement('p');
      empty.className = 'micro';
      empty.textContent = 'No unknown-protocol observations.';
      area.append(empty);
    }
    if (Object.hasOwn(d, 'capture')) {
      const details = renderCapture(doc, d.capture);
      details.open = captureOpen;
      area.append(details);
    }
  }
  function init(doc, transport = root.fetch, clocks = root) {
    const area = doc.getElementById('unknownProtocol');
    const message = doc.getElementById('unknownProtocolMessage');
    const clock = typeof clocks.now === 'function' ? () => clocks.now() : () => Date.now();
    const timerApi = {
      setTimeout: (fn, ms) => (typeof clocks.setTimeout === 'function' ? clocks.setTimeout(fn, ms) : setTimeout(fn, ms)),
      clearTimeout: (id) => (typeof clocks.clearTimeout === 'function' ? clocks.clearTimeout(id) : clearTimeout(id)),
    };
    let active = null;
    let stopped = false;
    const observed = 'Unknown-protocol observations live.';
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
        clearAndForget('Unknown-protocol diagnostics unavailable.');
        return;
      }
      if (error?.httpStatus === 404) {
        clearAndForget(unavailable(LABEL, error));
        return;
      }
      const text = aborted
        ? (doc.hidden === true ? 'Unknown-protocol diagnostics paused while the tab is not visible.' : 'Unknown-protocol diagnostics unavailable. Request timed out.')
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
    doc.getElementById('reloadUnknownProtocol').addEventListener('click', () => { void refresh(); });
    if (typeof doc.addEventListener === 'function') doc.addEventListener('visibilitychange', () => {
      if (doc.hidden === true) {
        if (active) {
          const request = active;
          active = null;
          timerApi.clearTimeout(request.timeout);
          request.controller.abort();
        }
        if (!held.mark('Unknown-protocol diagnostics paused while the tab is not visible.')) {
          clearSurface();
          message.textContent = 'Unknown-protocol diagnostics paused while the tab is not visible.';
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
  root.CatPlayUnknownProtocol = api;
  if (typeof document !== 'undefined' && document.getElementById('unknownProtocol')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
