/* No action is available until the firmware explicitly advertises one.
 * Same-origin/JSON/custom-header requirements are protocol-level protections,
 * NOT authentication; local-network exposure must be reviewed by firmware. */
(function (root) {
  'use strict';
  const { requireOk, unavailable } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL = '/api/v1/actions';
  const ACTIONS = Object.freeze([
    { id:'reconnect-phone', label:'Reconnect phone', description:'Interrupt the current phone session.' },
    { id:'rescan-usb', label:'Rescan USB', description:'May briefly disconnect the head unit.' },
    { id:'restart-service', label:'Restart CatPlay', description:'Stops projection while CatPlay restarts.' },
    { id:'reboot-dongle', label:'Reboot dongle', description:'Stops projection and temporarily disconnects this page.' },
  ]);
  const MAX_BYTES = 2048;
  function validate(raw) {
    if (typeof raw !== 'string' || raw.length > MAX_BYTES) throw new Error('Invalid actions');
    let data;
    try { data = JSON.parse(raw); } catch { throw new Error('Invalid actions'); }
    if (!data || typeof data !== 'object' || Array.isArray(data) || Object.keys(data).length !== 2 ||
      !Object.hasOwn(data,'schema_version') || !Object.hasOwn(data,'available') || data.schema_version !== 1 ||
      !Array.isArray(data.available) || data.available.length > ACTIONS.length ||
      new Set(data.available).size !== data.available.length ||
      data.available.some((id) => typeof id !== 'string' || !ACTIONS.some((a) => a.id === id))) {
      throw new Error('Invalid actions');
    }
    return data.available;
  }
  async function get(fetcher) {
    const controller = new AbortController(); const timeout = setTimeout(() => controller.abort(), 4000);
    try {
      const response = await fetcher(URL,{method:'GET',credentials:'same-origin',redirect:'error',cache:'no-store',signal:controller.signal});
      requireOk(response);
      const raw = await response.text();
      if (new TextEncoder().encode(raw).length > MAX_BYTES) throw new Error('Invalid actions');
      return validate(raw);
    } finally {clearTimeout(timeout);}
  }
  function init(doc, fetcher = root.fetch, clock = Date.now, prefs = root.CatPlayPrefs) {
    let ready = new Set();
    let pending = null;
    let busy = false;
    let refreshing = false;
    const message = doc.getElementById('actionsMessage');
    const buttons = ACTIONS.map((action) => ({ action, button: doc.getElementById('action-' + action.id) }));
    // allow_quick_actions=false limits this local feature; it is not authentication.
    const blocked = () => prefs?.blockedMessage?.('quick_actions') || null;
    function reset() {
      const off = blocked() !== null;
      for (const {action,button} of buttons) {
        button.textContent = action.label;
        button.disabled = off || busy || !ready.has(action.id);
      }
    }
    async function refresh() {
      if (busy || refreshing) return;
      const off = blocked();
      if (off !== null) { ready = new Set(); pending = null; reset(); message.textContent = off; return; }
      refreshing = true;
      ready = new Set(); pending = null; reset();
      try {
        ready = new Set(await get(fetcher));
        message.textContent = ready.size ? 'Available commands are reported by this firmware. Choose one twice to confirm.' : 'Firmware advertises no available commands.';
      } catch (error) {
        message.textContent = unavailable('Quick actions', error, 'The device did not advertise any commands. Refresh to retry.');
      } finally { refreshing = false; reset(); }
    }
    async function run(id) {
      if (blocked() !== null) { pending = null; ready = new Set(); reset(); message.textContent = blocked(); return; }
      if (busy || !ready.has(id) || !ACTIONS.some((action) => action.id === id)) return;
      const action = ACTIONS.find((a) => a.id === id);
      if (!pending || pending.id !== id || clock() > pending.until) {
        pending = {id, until:clock() + 10000};reset();
        doc.getElementById('action-' + id).textContent = `Confirm ${action.label}`;
        message.textContent = action.description + ' Select Confirm within 10 seconds to proceed.';
        return;
      }
      pending = null;busy = true; reset();
      try {
        const controller = new AbortController();
        const timer = setTimeout(() => controller.abort(), 4000);
        let response;
        try {
          response = await fetcher(`${URL}/${id}`,{
            method:'POST',credentials:'same-origin',redirect:'error',cache:'no-store',
            headers:{'Content-Type':'application/json','X-CatPlay-Action':'1'},
            body:'{"confirm":true}',signal:controller.signal,
          });
        } finally {clearTimeout(timer);}
        requireOk(response);
        if (response.status !== 202) throw new Error('Unexpected action response');
        ready.delete(id); // One request, not a retry loop.
        message.textContent = `${action.label}: request accepted. Check the device for the result.`;
      } catch (error) {
        ready.clear();
        message.textContent = error?.httpStatus === 409 || error?.httpStatus === 429
          ? `${action.label}: device busy or cooling down. Refresh available actions before trying again.`
          : `${action.label}: not confirmed. Check the device and refresh actions before trying again.`;
      } finally { busy = false; reset(); }
    }
    for (const {action,button} of buttons) button.addEventListener('click', () => { void run(action.id); });
    doc.getElementById('reloadActions').addEventListener('click', () => {void refresh();});
    let wasBlocked = blocked() !== null;
    prefs?.onChange?.(() => { const now = blocked() !== null; if (now !== wasBlocked) { wasBlocked = now; void refresh(); } });
    reset();
    // The first list GET waits until /props has settled, so a device that turned
    // quick actions off never sees a request. Without a preferences store, or if
    // the first /props read already finished, load now.
    if (!prefs?.isSettled || prefs.isSettled()) void refresh();
    else {
      message.textContent = 'Waiting for device settings before listing quick actions…';
      let off = () => {};
      off = prefs.onChange(() => { if (prefs.isSettled()) { off(); void refresh(); } }) || off;
    }
    return { refresh, run };
  }
  const api = { ACTIONS, validate, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayQuickActions = api;
  if (typeof document !== 'undefined' && document.getElementById('reloadActions')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
