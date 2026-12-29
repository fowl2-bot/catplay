/* Explicit, redacted client-side support export. This has no automatic
 * network activity, storage, backend write, raw log, or external upload. */
(function (root) {
  'use strict';
  const { responseNow } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const STATUS_URL = '/api/v1/status';
  const SYSTEM_URL = '/api/v1/diagnostics/system';
  const HEADUNIT_URL = '/api/v1/diagnostics/headunit';
  const MAX_BYTES = 16384;
  function makeReport(raw, now = Date.now(), apis = {
    status: root.CatPlayStatus, diagnostics: root.CatPlayDiagnostics,
  }, generatedAt = now) {
    const report = {
      report_version: 1,
      generated_at: new Date(generatedAt).toISOString(),
      description: 'User-initiated, redacted CatPlay device diagnostics. Missing sections were unavailable or stale.',
      status: null,
      system: null,
      headunit: null,
    };
    try {
      const d = apis.status.validateSnapshot(raw.status);
      if (apis.status.buildModel(d, now).freshness === 'fresh') report.status = {
        captured_at: d.captured_at,
        engine: d.source.availability,
        links: { car_usb: d.links.car_usb, phone_session: d.links.phone_session, bluetooth: d.links.bluetooth, wifi: d.links.wifi },
        display: { main: d.displays.main, alternate: d.displays.alternate,
          width_px: d.displays.negotiated.width_px, height_px: d.displays.negotiated.height_px,
          max_fps: d.displays.negotiated.max_fps },
        last_error: { code: d.last_error.code, origin: d.last_error.origin },
      };
    } catch { /* Unavailable or invalid fields are omitted, never exported raw. */ }
    try {
      const d = apis.diagnostics.validateSystem(raw.system);
      const age = now - Date.parse(d.sampled_at);
      if (age >= -5000 && age <= 60000) report.system = {
        sampled_at: d.sampled_at,
        mem_total_bytes: d.mem_total_bytes,
        mem_available_bytes: d.mem_available_bytes,
        process_rss_bytes: d.process_rss_bytes,
        uptime_seconds: d.uptime_seconds,
        load_1: d.load_1, load_5: d.load_5, load_15: d.load_15,
      };
    } catch { /* Preserve explicit missing, not raw errors. */ }
    try {
      const d = apis.diagnostics.validateHeadunit(raw.headunit);
      const age = now - Date.parse(d.car_observed_at);
      if (age >= -5000 && age <= 60000) report.headunit = {
        observed_at: d.car_observed_at,
        hid_devices_count: d.hid_devices_count,
        displays_count: d.displays.length,
        car_enabled: { ...d.car_enabled },
        phone_negotiated: d.phone_negotiated === null ? null : { ...d.phone_negotiated },
      };
    } catch { /* Some firmware images do not expose this endpoint. */ }
    return report;
  }
  async function get(url, transport, clock) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 4000);
    try {
      const response = await transport(url, {
        method: 'GET', credentials: 'same-origin', redirect: 'error', cache: 'no-store', signal: controller.signal,
      });
      if (!response.ok) return null;
      const text = await response.text();
      if (new TextEncoder().encode(text).length > MAX_BYTES) return null;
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
  function init(doc, transport = root.fetch, deliver = download, clock = Date.now) {
    const button = doc.getElementById('downloadReport');
    const message = doc.getElementById('supportMessage');
    let pending = false;
    async function exportReport() {
      if (pending) return;
      pending = true;
      button.disabled = true;
      message.textContent = 'Gathering available diagnostics…';
      try {
        const [status, system, headunit] = await Promise.all([
          get(STATUS_URL, transport, clock), get(SYSTEM_URL, transport, clock), get(HEADUNIT_URL, transport, clock),
        ]);
        const responses = [status, system, headunit].filter(Boolean);
        const wallNow = clock();
        const deviceNow = responses.length ? responses[0].now : wallNow;
        const report = makeReport({
          status: status?.raw ?? null,
          system: system?.raw ?? null,
          headunit: headunit?.raw ?? null,
        }, deviceNow, undefined, wallNow);
        const json = JSON.stringify(report, null, 2) + '\n';
        const date = new Date(wallNow).toISOString().slice(0, 10);
        deliver(doc, json, `catplay-support-${date}.json`);
        message.textContent = 'Redacted report downloaded. Review it before sharing.';
      } catch {
        message.textContent = 'Unable to export on this browser. No data was sent elsewhere.';
      } finally {
        pending = false;
        button.disabled = false;
      }
    }
    button.addEventListener('click', () => { void exportReport(); });
    return { exportReport };
  }
  const api = { makeReport, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlaySupport = api;
  if (typeof document !== 'undefined' && document.getElementById('downloadReport')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
