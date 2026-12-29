/* Optional device-side read-only diagnostics. Existing status-v1 always
 * supplies baseline Wi-Fi and version observations. No invented telemetry. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, expiry } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const WIFI_URL = '/api/v1/diagnostics/wifi';
  const FIRMWARE_URL = '/api/v1/firmware';
  const MAX_BYTES = 4096;
  function fail() { throw new Error('Unsupported or invalid device diagnostics'); }
  function object(value, keys) {
    if (!value || typeof value !== 'object' || Array.isArray(value) ||
        Object.keys(value).length !== keys.length || Object.keys(value).some((k) => !keys.includes(k))) fail();
  }
  function timestamp(v) {
    if (typeof v !== 'string' || v.length > 35 || !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(v)) fail();
    const n = Date.parse(v);
    const [year, month, day] = v.slice(0, 10).split('-').map(Number);
    if (!Number.isFinite(n) || year < 1 || month < 1 || month > 12 || day < 1 ||
        day > new Date(Date.UTC(year, month, 0)).getUTCDate()) fail();
    return n;
  }
  function stringOrNull(v) {
    if (v !== null && (typeof v !== 'string' || v.length > 72 || !/^[A-Za-z0-9][A-Za-z0-9 ._+:/()-]*$/.test(v))) fail();
  }
  function integerOrNull(v, min, max) {
    if (v !== null && (!Number.isSafeInteger(v) || v < min || v > max)) fail();
  }
  function parse(raw) {
    if (typeof raw !== 'string' || raw.length > MAX_BYTES) fail();
    try { return JSON.parse(raw); } catch { fail(); }
  }
  function validateWifi(raw) {
    const d = parse(raw);
    object(d, ['schema_version','sampled_at','state','mode','channel','frequency_mhz','signal_dbm','client_count','tx_retries','disconnects']);
    if (d.schema_version !== 1 || !['unknown','unavailable','disconnected','connecting','connected'].includes(d.state) ||
        !['unknown','ap','station'].includes(d.mode)) fail();
    timestamp(d.sampled_at);
    integerOrNull(d.channel, 1, 196);
    integerOrNull(d.frequency_mhz, 2300, 7200);
    integerOrNull(d.signal_dbm, -120, 0);
    integerOrNull(d.client_count, 0, 64);
    integerOrNull(d.tx_retries, 0, 1000000000);
    integerOrNull(d.disconnects, 0, 1000000000);
    if (d.mode !== 'station' && d.signal_dbm !== null) fail();
    if (d.mode === 'station' && d.client_count !== null) fail();
    if (['disconnected', 'unavailable'].includes(d.state) &&
        (d.signal_dbm !== null || ![null, 0].includes(d.client_count))) fail();
    return d;
  }
  function validateFirmware(raw) {
    const d = parse(raw);
    object(d, ['schema_version','sampled_at','firmware_version','kernel_release','rootfs_version','build_id','storage_total_bytes','storage_free_bytes','update_state']);
    if (d.schema_version !== 1 || !['unknown','idle','updating','failed'].includes(d.update_state)) fail();
    timestamp(d.sampled_at);
    for (const key of ['firmware_version','kernel_release','rootfs_version','build_id']) stringOrNull(d[key]);
    integerOrNull(d.storage_total_bytes, 1, 1099511627776);
    integerOrNull(d.storage_free_bytes, 0, 1099511627776);
    if (d.storage_total_bytes !== null && d.storage_free_bytes !== null && d.storage_free_bytes > d.storage_total_bytes) fail();
    return d;
  }
  function text(doc, id, value) { doc.getElementById(id).textContent = value === null || value === undefined || value === '' ? 'Unknown' : String(value); }
  function formatBytes(value) { return value === null || value === undefined ? 'Unknown' : `${(value/1048576).toFixed(1)} MiB`; }
  function status(snapshot, doc) {
    text(doc,'wifiLinkState', snapshot?.links.wifi || 'Unknown');
    text(doc,'firmwareEngine', snapshot?.revisions.engine || null);
    text(doc,'firmwareVersion', snapshot?.revisions.firmware || null);
    text(doc,'firmwareSoc', snapshot?.platform.soc || null);
    text(doc,'firmwareRam', formatBytes(snapshot?.platform.ram_bytes));
  }
  async function get(url, fetcher, clock) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 4000);
    try {
      const response = await fetcher(url, {
        method: 'GET', credentials: 'same-origin', cache: 'no-store', redirect: 'error', signal: controller.signal,
      });
      requireOk(response);
      const raw = await response.text();
      if (new TextEncoder().encode(raw).length > MAX_BYTES) fail();
      return { raw, now: responseNow(response, clock) };
    } finally { clearTimeout(timeout); }
  }
  function init(doc, fetcher = root.fetch, clock = Date.now, timers = root) {
    const wifiExpiry = expiry(clock, timers);
    const firmwareExpiry = expiry(clock, timers);
    function clearWifi(message) {
      wifiExpiry.cancel();
      doc.getElementById('wifiDetails').replaceChildren();
      root.CatPlayRadioHistorySession?.unavailable();
      text(doc,'wifiDetailsMessage',message);
    }
    function clearFirmware(message) {
      firmwareExpiry.cancel();
      doc.getElementById('firmwareDetails').replaceChildren();
      text(doc,'firmwareDetailsMessage',message);
    }
    let busyWifi = false, busyFirmware = false;
    async function wifi() {
      if (busyWifi) return;
      busyWifi = true;
      const area = doc.getElementById('wifiDetails');
      try {
        const { raw, now } = await get(WIFI_URL, fetcher, clock);
        const d = validateWifi(raw);
        const sampledAt = timestamp(d.sampled_at);
        requireFresh(sampledAt, now);
        const labels = [
          ['Mode', d.mode.toUpperCase()], ['Observed state', d.state],
          ['Channel', d.channel], ['Frequency', d.frequency_mhz === null ? null : `${d.frequency_mhz} MHz`],
          ['Received signal (station only)', d.signal_dbm === null ? null : `${d.signal_dbm} dBm`],
          ['Connected clients', d.client_count], ['TX retries (cumulative)', d.tx_retries],
          ['Disconnects (cumulative)', d.disconnects],
        ];
        area.replaceChildren();
        for (const [name, value] of labels) {
          const row = doc.createElement('div'); row.className = 'metric';
          const label = doc.createElement('span'); label.className = 'metric-label'; label.textContent = name;
          const field = doc.createElement('span'); field.className = 'value'; field.textContent = value === null ? 'Unknown' : String(value);
          row.append(label, field); area.append(row);
        }
        root.CatPlayRadioHistorySession?.record(d);
        text(doc,'wifiDetailsMessage','Observed radio diagnostics; counters are cumulative, not interference measurements.');
        wifiExpiry.schedule(sampledAt, () => clearWifi('Radio measurements expired. Refresh to retry.'), 60000, now);
      } catch (error) {
        clearWifi(unavailable('Detailed radio measurements', error));
      } finally { busyWifi = false; }
    }
    async function firmware() {
      if (busyFirmware) return;
      busyFirmware = true;
      const area = doc.getElementById('firmwareDetails');
      try {
        const { raw, now } = await get(FIRMWARE_URL, fetcher, clock);
        const d = validateFirmware(raw);
        const sampledAt = timestamp(d.sampled_at);
        requireFresh(sampledAt, now);
        const items = [
          ['Reported image version',d.firmware_version], ['Kernel',d.kernel_release],
          ['Root filesystem',d.rootfs_version],['Build',d.build_id],
          ['Storage capacity',formatBytes(d.storage_total_bytes)],
          ['Storage available',formatBytes(d.storage_free_bytes)],
          ['Update state',d.update_state === 'unknown' ? null : d.update_state],
        ];
        area.replaceChildren();
        for (const [name, value] of items) {
          const row = doc.createElement('div');row.className = 'metric';
          const label = doc.createElement('span');label.className = 'metric-label';label.textContent = name;
          const field = doc.createElement('span');field.className = 'value';field.textContent = value === null ? 'Unknown' : value;
          row.append(label,field);area.append(row);
        }
        text(doc,'firmwareDetailsMessage','Optional device build information observed.');
        firmwareExpiry.schedule(sampledAt, () => clearFirmware('Build, storage and update details expired. Refresh to retry.'), 60000, now);
      } catch (error) {
        clearFirmware(unavailable('Build, storage and update details', error));
      } finally { busyFirmware = false; }
    }
    doc.getElementById('reloadWifi').addEventListener('click', () => { void wifi(); });
    doc.getElementById('reloadFirmware').addEventListener('click', () => { void firmware(); });
    void wifi(); void firmware();
    return { wifi, firmware };
  }
  const api = { validateWifi, validateFirmware, status, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayDeviceFeatures = api;
  if (typeof document !== 'undefined' && document.getElementById('wifiDetails')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
