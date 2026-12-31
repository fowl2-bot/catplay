/* Phone control and device name (ISSUE-1127, firmware routes from #1125).
 * 202 only means a command was queued; the outcome comes from the status GET.
 * Error bodies are only matched against known codes, never displayed. */
(function (root) {
  'use strict';
  const { requireOk, unavailable } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const CONTROL_URL = '/api/v1/phones/control';
  const NAME_URL = '/api/v1/device/name';
  const MAX_BYTES = 2048;
  const MAX_PHONES = 16;
  const MAX_NAME_BYTES = 32;
  const ID = /^[A-Za-z0-9_-]{1,32}$/;
  const STATUS_KEYS = Object.freeze(['id', 'result', 'error', 'user_disconnected', 'priority_count', 'recent_ids']);
  const FAILURES = Object.freeze({
    malformed: 'the receiver could not read the request',
    unsupported_version: 'the receiver does not support this request version',
    unknown_command: 'the receiver does not know this command',
    invalid_address: 'the receiver rejected the address',
    no_receiver: 'the wireless receiver was not ready',
    failed: 'the receiver could not complete it',
  });
  const REJECTIONS = Object.freeze({
    invalid_request: 'the request was not accepted',
    invalid_id: 'the request id was not accepted',
    unknown_command: 'this firmware does not know the command',
    invalid_mac_count: 'the number of addresses is not allowed',
    invalid_address: 'an address is not allowed',
  });
  const COMMANDS = Object.freeze({
    disconnect_phone: { button: 'phoneDisconnect', label: 'Disconnect phone', confirm: 'Projection will stop.' },
    resume_phone_connections: { button: 'phoneResume', label: 'Resume auto-connect' },
    forget_phone: { button: 'phoneForget', label: 'Forget phone', confirm: 'The phone must be paired again.' },
    set_phone_priority: { button: 'phonePrioritySave', label: 'Save priority order' },
  });

  function validateStatus(raw) {
    const fail = () => { throw new Error('Invalid phone control status'); };
    if (typeof raw !== 'string' || raw.length > MAX_BYTES) fail();
    let data;
    try { data = JSON.parse(raw); } catch { fail(); }
    const isId = (value) => typeof value === 'string' && ID.test(value);
    if (!data || typeof data !== 'object' || Array.isArray(data) ||
      Object.keys(data).length !== STATUS_KEYS.length || !STATUS_KEYS.every((key) => Object.hasOwn(data, key)) ||
      !(data.id === null || isId(data.id)) || !['none', 'ok', 'error'].includes(data.result) ||
      !(data.error === null || Object.hasOwn(FAILURES, data.error)) ||
      (data.result === 'error') !== (data.error !== null) || typeof data.user_disconnected !== 'boolean' ||
      !(data.priority_count === null || (Number.isInteger(data.priority_count) &&
        data.priority_count >= 0 && data.priority_count <= MAX_PHONES)) ||
      !Array.isArray(data.recent_ids) || data.recent_ids.length > MAX_PHONES || !data.recent_ids.every(isId)) fail();
    return data;
  }
  function validMac(mac) {
    return /^[0-9A-Fa-f]{2}(:[0-9A-Fa-f]{2}){5}$/.test(mac) && !/^(00:){5}00$|^(ff:){5}ff$/i.test(mac);
  }
  /* One address per line (commas also separate). Returns null if any is
   * invalid, repeated, or there are too many. */
  function parsePriority(text) {
    const macs = text.split(/[\n,]/).map((line) => line.trim()).filter(Boolean);
    if (macs.length > MAX_PHONES || !macs.every(validMac) ||
      new Set(macs.map((mac) => mac.toUpperCase())).size !== macs.length) return null;
    return macs;
  }
  function nameProblem(name) {
    if (!name) return 'Enter a name.';
    if (name !== name.trim()) return 'Remove spaces at the start or end.';
    if (/[\p{Cc}\u200b-\u200f\u2028-\u202e\u2066-\u2069\ufeff]/u.test(name))
      return 'Remove control or invisible direction characters.';
    if (new TextEncoder().encode(name).length > MAX_NAME_BYTES) return `The name is longer than ${MAX_NAME_BYTES} bytes.`;
    return null;
  }
  // getRandomValues, not randomUUID: the dashboard is served over plain HTTP.
  function newId() {
    const bytes = root.crypto.getRandomValues(new Uint8Array(16));
    return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
  }
  async function request(fetcher, url, options) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 4000);
    try {
      const response = await fetcher(url, { ...options, credentials: 'same-origin', redirect: 'error',
        cache: 'no-store', signal: controller.signal });
      return { response, raw: await response.text() };
    } finally { clearTimeout(timeout); }
  }
  async function getStatus(fetcher) {
    const { response, raw } = await request(fetcher, CONTROL_URL, { method: 'GET' });
    requireOk(response);
    return validateStatus(raw);
  }
  function errorCode(raw) {
    try { return raw.length <= MAX_BYTES ? JSON.parse(raw).error : null; } catch { return null; }
  }
  function refusal(response, raw) {
    const code = errorCode(raw);
    if (response.status === 403) return code === 'disabled_by_preference'
      ? 'refused (403). Quick actions are turned off by the device setting allow_quick_actions.'
      : 'refused (403). The device denied this request.';
    if (response.status === 409) return 'refused (409). The device is in recovery mode and cannot save changes.';
    if (response.status === 404 || response.status === 405)
      return `unavailable (${response.status}). This firmware does not support it.`;
    if (response.status === 503) return 'unavailable (503). The device could not save the request.';
    if (response.status === 400 && Object.hasOwn(REJECTIONS, code)) return `rejected: ${REJECTIONS[code]}.`;
    return 'not accepted by the device. Refresh and check before trying again.';
  }

  function init(doc, fetcher = root.fetch, clock = Date.now, prefs = root.CatPlayPrefs,
    wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms)), makeId = newId) {
    const el = (id) => doc.getElementById(id);
    const message = el('phoneControlMessage');
    const nameMessage = el('deviceNameMessage');
    const blocked = () => prefs?.blockedMessage?.('quick_actions') || null;
    let status = null;
    let statusProblem = 'Checking phone control…';
    let busy = false;
    let naming = false;
    let generation = 0;
    let pending = null;

    function show() {
      const set = (id, text) => { el(id).textContent = text; };
      set('phoneControlAuto', !status ? 'Unknown'
        : status.user_disconnected ? 'Paused after disconnect' : 'Not paused');
      set('phoneControlPriority', status?.priority_count ?? 'Unknown');
      set('phoneControlId', !status ? 'Unknown' : status.id ?? 'None yet');
      set('phoneControlResult', !status ? 'Unknown' : { none: 'None yet', ok: 'Succeeded', error: 'Failed' }[status.result]);
      set('phoneControlError', !status ? 'Unknown' : status.error ? `${status.error}: ${FAILURES[status.error]}` : 'None');
      set('phoneControlRecent', !status ? 'Unknown' : status.recent_ids.join(', ') || 'None');
    }
    function controls() {
      const off = busy || !status || blocked() !== null;
      for (const [command, { button, label }] of Object.entries(COMMANDS)) {
        el(button).disabled = off;
        el(button).textContent = pending?.command === command ? `Confirm ${label}` : label;
      }
      el('reloadPhoneControl').disabled = busy;
    }
    function idleMessage() {
      return blocked() ?? statusProblem ??
        'Showing the last status the receiver reported. Changes are queued, then confirmed here.';
    }
    async function load() {
      const mine = ++generation;
      try {
        const next = await getStatus(fetcher);
        if (mine !== generation) return false;
        status = next; statusProblem = null;
      } catch (error) {
        if (mine !== generation) return false;
        status = null;
        statusProblem = unavailable('Phone control', error, 'The receiver has not published a status. Refresh to retry.');
      }
      show();
      return status !== null;
    }
    async function refresh() {
      if (busy) return;
      pending = null;
      await load();
      message.textContent = idleMessage();
      controls();
    }
    async function follow(id, label) {
      message.textContent = `${label}: queued. Waiting for the receiver…`;
      for (let attempt = 0; attempt < 5; attempt += 1) {
        await wait(1000);
        if (!await load()) continue;
        if (status.id === id) {
          message.textContent = status.result === 'error'
            ? `${label}: failed, ${FAILURES[status.error]}.` : `${label}: the receiver reports success.`;
          return;
        }
        if (status.recent_ids.includes(id)) {
          message.textContent = `${label}: handled, but a newer request replaced its result.`;
          return;
        }
      }
      message.textContent = `${label}: queued, not yet confirmed. Refresh phone control to check.`;
    }
    function read(command) {
      if (command === 'forget_phone') {
        const mac = el('phoneForgetMac').value.trim();
        return validMac(mac) ? { macs: [mac] } : { problem: 'Enter one address as AA:BB:CC:DD:EE:FF.' };
      }
      if (command === 'set_phone_priority') {
        const macs = parsePriority(el('phonePriorityList').value);
        return macs ? { macs, confirm: macs.length ? null : 'An empty list clears the saved priority order.' }
          : { problem: `Enter up to ${MAX_PHONES} different addresses as AA:BB:CC:DD:EE:FF, one per line.` };
      }
      return { macs: [] };
    }
    async function run(command) {
      if (!Object.hasOwn(COMMANDS, command) || busy || !status) return;
      const { label } = COMMANDS[command];
      if (blocked() !== null) { pending = null; controls(); message.textContent = blocked(); return; }
      const input = read(command);
      if (input.problem) { pending = null; controls(); message.textContent = input.problem; return; }
      const confirm = input.confirm !== undefined ? input.confirm : COMMANDS[command].confirm;
      const key = input.macs.join();
      if (confirm && !(pending?.command === command && pending.key === key && clock() <= pending.until)) {
        pending = { command, key, until: clock() + 10000 };
        controls();
        message.textContent = `${confirm} Select Confirm within 10 seconds to proceed.`;
        return;
      }
      pending = null; busy = true; controls();
      try {
        const id = makeId();
        message.textContent = `${label}: sending…`;
        const { response, raw } = await request(fetcher, CONTROL_URL, {
          method: 'POST', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ id, command, macs: input.macs }),
        });
        if (response.status === 202) await follow(id, label);
        else message.textContent = `${label}: ${refusal(response, raw)}`;
      } catch {
        message.textContent = `${label}: not confirmed. Refresh phone control before trying again.`;
      } finally { busy = false; controls(); }
    }
    async function saveName() {
      if (naming) return;
      const name = el('deviceName').value;
      const problem = nameProblem(name);
      if (problem) { nameMessage.textContent = problem; return; }
      naming = true; el('deviceNameSave').disabled = true;
      nameMessage.textContent = 'Saving name…';
      try {
        const { response, raw } = await request(fetcher, NAME_URL, {
          method: 'PUT', headers: { 'Content-Type': 'text/plain; charset=utf-8' }, body: name,
        });
        if (response.ok) nameMessage.textContent =
          'Saved. The Bluetooth name changes at the next boot; the Wi-Fi network name is unchanged.';
        else if (response.status === 400 && errorCode(raw) === 'invalid_name')
          nameMessage.textContent = 'Device name rejected by the device. Use 1 to 32 bytes of ordinary text.';
        else nameMessage.textContent = `Device name: ${refusal(response, raw)}`;
      } catch {
        nameMessage.textContent = 'Device name: not confirmed. Check the device before trying again.';
      } finally { naming = false; el('deviceNameSave').disabled = false; }
    }

    for (const [command, { button }] of Object.entries(COMMANDS))
      el(button).addEventListener('click', () => { void run(command); });
    el('reloadPhoneControl').addEventListener('click', () => { void refresh(); });
    el('deviceNameSave').addEventListener('click', () => { void saveName(); });
    let wasBlocked = blocked();
    prefs?.onChange?.(() => {
      if (blocked() === wasBlocked) return;
      wasBlocked = blocked(); pending = null; controls();
      if (!busy) message.textContent = idleMessage();
    });
    show(); controls();
    const ready = refresh();
    return { refresh, run, saveName, ready };
  }
  const api = { validateStatus, validMac, parsePriority, nameProblem, newId, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayPhoneControl = api;
  if (typeof document !== 'undefined' && document.getElementById('phoneControlMessage')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
