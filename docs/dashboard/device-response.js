/* Interpret firmware failures without reading or displaying error bodies. */
(function (root) {
  'use strict';
  function requireOk(response) {
    if (response.ok) return;
    const error = new Error('Device request failed');
    error.httpStatus = response.status;
    throw error;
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
    function schedule(sampledAt, clear, maxAge = 60000) {
      cancel();
      const remaining = Math.max(0, Math.min(maxAge, maxAge - (clock() - sampledAt)));
      timer = timers.setTimeout(clear, remaining);
      timer?.unref?.();
    }
    return { cancel, schedule };
  }
  const api = { requireOk, requireFresh, unavailable, expiry };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayDeviceResponse = api;
})(typeof window === 'undefined' ? globalThis : window);
