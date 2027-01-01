/* Read-only, evidence-based connection story for the CatPlay admin UI.
 * Consumes only strictly validated status-v1; never infers vehicle motion,
 * pairing success, or active projection from unknown capabilities. */
(function (root) {
  'use strict';
  const unknown = { label: 'Unknown', tone: 'unknown' };
  function state(value, kind) {
    if (value === 'unknown' || value === null) return unknown;
    if (kind === 'engine') {
      if (value === 'available') return { label: 'Available', tone: 'good' };
      return { label: 'Unavailable', tone: 'bad' };
    }
    if (kind === 'display') {
      const [main, alternate] = value;
      if (main === 'active' || alternate === 'active') return { label: 'Active observed', tone: 'good' };
      if (main === 'negotiated' || alternate === 'negotiated' || main === 'offered' || alternate === 'offered')
        return { label: 'Negotiating', tone: 'pending' };
      if (main === 'unknown' || alternate === 'unknown') return unknown;
      if (main === 'unsupported' && alternate === 'unsupported') return { label: 'Unsupported', tone: 'muted' };
      return { label: 'Not active', tone: 'muted' };
    }
    if (value === 'connected') return { label: 'Connected', tone: 'good' };
    if (value === 'connecting' || value === 'paired') return { label: value === 'paired' ? 'Paired' : 'Connecting', tone: 'pending' };
    if (value === 'disconnected') return { label: 'Disconnected', tone: 'bad' };
    if (value === 'unavailable') return { label: 'Unavailable', tone: 'bad' };
    return unknown;
  }
  function plan(snapshot) {
    if (!snapshot) return {
      title: 'Waiting for a fresh snapshot',
      detail: 'Refresh to check the device. A missing status feed does not tell us whether your phone is connected.',
      tone: 'unknown', stages: [unknown, unknown, unknown, unknown],
    };
    const engine = state(snapshot.source.availability, 'engine');
    const usb = state(snapshot.links.car_usb, 'link');
    const phone = state(snapshot.links.phone_session, 'link');
    const display = state([snapshot.displays.main, snapshot.displays.alternate], 'display');
    const stages = [engine, usb, phone, display];
    if (engine.tone === 'bad') return { title: 'Engine unavailable',
      detail: 'The status source reports unavailable. Check the CatPlay service before troubleshooting pairing.', tone: 'bad', stages };
    if (usb.tone === 'bad') return { title: 'Check the head-unit USB link',
      detail: 'The USB session is not connected. Check dongle power, cable and the head-unit USB port.', tone: 'bad', stages };
    if (phone.tone === 'bad') return { title: 'Phone session disconnected',
      detail: 'Check CarPlay is enabled on your phone and complete pairing. This page cannot pair the phone for you.', tone: 'bad', stages };
    if (display.tone === 'good') return { title: 'Display activity observed',
      detail: 'At least one display was active when this snapshot was captured. Confirm the picture on your head unit.', tone: 'good', stages };
    if (stages.some((stage) => stage.tone === 'pending')) return { title: 'Connection in progress',
      detail: 'A connection or display negotiation is underway. Wait briefly, then refresh to check the next stage.', tone: 'pending', stages };
    if (phone.tone === 'good' && display.tone === 'muted') return { title: 'Waiting for an active display',
      detail: 'The phone session is connected, but no active display was observed. Check the head-unit source.', tone: 'pending', stages };
    return { title: 'Some signals are still unknown',
      detail: 'Unobserved capabilities are not treated as connected, failed or safe to use. Refresh after reconnecting.', tone: 'unknown', stages };
  }
  function render(snapshot, doc, stale = false) {
    let result = plan(snapshot);
    // A stale snapshot stays readable but never carries a live tone.
    if (stale && snapshot) result = { title: `Last known (stale): ${result.title}`, detail: result.detail, tone: 'unknown',
      stages: result.stages.map((s) => ({ label: `${s.label} (stale)`, tone: 'unknown' })) };
    doc.getElementById('connectionTitle').textContent = result.title;
    doc.getElementById('nextAction').textContent = result.detail;
    const badge = doc.getElementById('statusBadge');
    badge.textContent = snapshot ? 'Fresh snapshot' : 'Waiting for status';
    badge.className = 'status-badge tone-' + (snapshot ? result.tone : 'unknown');
    for (const [i, stage] of result.stages.entries()) {
      const item = doc.getElementById(['stageEngine', 'stageUsb', 'stagePhone', 'stageDisplay'][i]);
      item.className = 'step tone-' + stage.tone;
      doc.getElementById(['stageEngineValue', 'stageUsbValue', 'stagePhoneValue', 'stageDisplayValue'][i]).textContent = stage.label;
    }
    renderSession(snapshot, doc, stale);
    return result;
  }
  /* status-v1 has no RTSP or SETUP fields, so only Pair and Active can ever be
   * observed. A connected session marks Pair as inferred; every other step stays
 * "not reported". */
  const SESSION_STEPS = Object.freeze(['invite', 'info', 'pair', 'setup', 'record', 'active', 'teardown']);
  function sessionStep(snapshot) {
    if (!snapshot) return null;
    const { phone_session: phone } = snapshot.links;
    if (phone === 'paired') return 'pair';
    if (phone === 'connected' && [snapshot.displays.main, snapshot.displays.alternate].includes('active')) return 'active';
    return null;
  }
  function renderSession(snapshot, doc, stale = false) {
    const current = sessionStep(snapshot);
    for (const step of SESSION_STEPS) {
      const item = doc.getElementById('session-' + step);
      const value = doc.getElementById('session-' + step + '-value');
      if (!item || !value) continue;
      // A connected session implies pairing happened, but Pair was not observed.
      const inferred = step === 'pair' && snapshot?.links.phone_session === 'connected';
      item.className = 'step tone-' + (stale ? 'unknown' : step === current ? 'good' : inferred ? 'muted' : 'unknown');
      value.textContent = step === current ? (stale ? 'Observed earlier (stale)' : 'Observed now')
        : inferred ? 'Inferred (session connected)'
        : !snapshot || step === 'pair' || step === 'active' ? 'Unknown' : 'Not reported';
    }
  }
  const api = { state, plan, render, sessionStep };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayOverview = api;
  if (typeof document !== 'undefined' && document.querySelectorAll) {
    const links = document.querySelectorAll('.section-nav a');
    const updateNav = () => {
      const current = root.location.hash || '#status';
      for (const link of links) {
        if (link.getAttribute('href') === current) link.setAttribute('aria-current', 'location');
        else link.removeAttribute('aria-current');
      }
    };
    root.addEventListener('hashchange', updateNav);
    updateNav();
  }
})(typeof window === 'undefined' ? globalThis : window);
