/* Interpret firmware failures without reading or displaying error bodies. */
(function (root) {
  'use strict';
  /* A 403 also drops the route's retained observation, so a refusal can never
   * be answered later from page memory. */
  function requireOk(response, key) {
    if (response.ok) return;
    if (response.status === 403 && key) forget(key);
    const error = new Error('Device request failed');
    error.httpStatus = response.status;
    throw error;
  }
  function responseNow(response, fallback = Date.now) {
    let header;
    try { header = response?.headers?.get?.('date'); } catch { /* strict test transport */ }
    if (typeof header === 'string' && header.length <= 64) {
      const parsed = Date.parse(header);
      if (Number.isFinite(parsed)) return parsed;
    }
    return typeof fallback === 'function' ? fallback() : fallback;
  }
  function requireFresh(sampledAt, now, maxAge = 60000) {
    const age = now - sampledAt;
    if (Number.isFinite(age) && age >= -5000 && age <= maxAge) return;
    const error = new Error('Invalid observation timestamp');
    error.freshness = age < -5000 ? 'future' : 'stale';
    throw error;
  }
  function unavailable(label, error, noSource = 'No current observation was provided. Refresh to retry.') {
    switch (error?.httpStatus) {
      case 403: return `${label} unavailable (403). The device denied this request.`;
      case 404: return `${label} unavailable (404). This firmware does not expose the route.`;
      case 503: return `${label} unavailable (503). ${noSource}`;
    }
    if (error?.freshness === 'stale') return `${label} unavailable. The observation is stale. Refresh to retry.`;
    if (error?.freshness === 'future') return `${label} unavailable. Check the device and browser clocks.`;
    return `${label} unavailable. Refresh to retry.`;
  }
  function expiry(clock = Date.now, timers = root) {
    let timer;
    function cancel() {
      timers.clearTimeout(timer);
      timer = undefined;
    }
    function schedule(sampledAt, clear, maxAge = 60000, now = clock()) {
      cancel();
      const remaining = Math.max(0, Math.min(maxAge, maxAge - (now - sampledAt)));
      timer = timers.setTimeout(clear, remaining);
      timer?.unref?.();
    }
    return { cancel, schedule };
  }
  function ageText(ms) {
    const seconds = Math.floor(Math.max(0, ms) / 1000);
    return seconds < 120 ? `${seconds}s` : seconds < 7200 ? `${Math.floor(seconds / 60)}m` : `${Math.floor(seconds / 3600)}h`;
  }
  /* Tracks one on-screen observation. Expiry or a failed read never removes
   * it: show() gets a "Stale (last seen ...)" label, refreshed as it ages.
   * show(null) means the observation is current. Age is fixed against the
   * device clock at receipt, then advances on the browser clock. */
  function holder(clock, timers, maxAge, show) {
    let held = null;
    let timer;
    let why = '';
    let marked = false;
    const age = () => held.age + Math.max(0, clock() - held.at);
    const later = (fn, ms) => { timer = timers.setTimeout(fn, ms); timer?.unref?.(); };
    function cancel() {
      if (timer !== undefined) timers.clearTimeout(timer);
      timer = undefined;
    }
    function reset() { cancel(); held = null; marked = false; why = ''; }
    function mark(reason = why) {
      if (!held) return false;
      cancel();
      why = reason;
      const first = !marked;
      marked = true;
      const ms = age();
      show(`Stale (last seen ${ageText(ms)} ago). ${why || 'Refresh for a current reading.'}`, first);
      later(() => { mark(); }, ms < 120000 ? 10000 : 60000);
      return true;
    }
    function live(sampledAt, deviceNow) {
      reset();
      held = { age: Math.max(0, deviceNow - sampledAt), at: clock() };
      show(null);
      if (held.age > maxAge) mark();
      else later(() => { mark(); }, maxAge - held.age);
    }
    // For a hidden tab whose timers were delayed.
    function check() { if (held && age() >= maxAge) mark(); }
    return { live, mark, reset, check, isStale: () => marked };
  }
  function flag(element, stale) {
    if (stale) element?.setAttribute?.('data-stale', 'true');
    else element?.removeAttribute?.('data-stale');
  }
  /* Last valid raw observation per endpoint for the support export. Page memory
   * only. Callers validate before remembering. */
  const kept = new Map();
  function remember(key, raw, observedAt, deviceNow, receivedAt = Date.now()) {
    const age = deviceNow - observedAt;
    if (Number.isFinite(age) && age >= -5000) kept.set(key, { raw, ageMs: Math.max(0, age), receivedAt });
  }
  function retained(key, at = Date.now()) {
    const entry = kept.get(key);
    return entry ? { raw: entry.raw, ageMs: entry.ageMs + Math.max(0, at - entry.receivedAt) } : null;
  }
  function forget(key) {
    if (key === undefined) kept.clear();
    else kept.delete(key);
  }
  const api = { requireOk, responseNow, requireFresh, unavailable, expiry, ageText, holder, flag, remember, retained, forget };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayDeviceResponse = api;
})(typeof window === 'undefined' ? globalThis : window);
