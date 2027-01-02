/* CatPlay device WebUI. Same-origin GET /props and explicit PUT /prop/name are
 * compatible with upstream carlinkit-otalib. Optional status-v1 GET is additive.
 * This client is NOT authorization; the firmware server owns access control. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const catalog = typeof module !== 'undefined' && module.exports
    ? require('./settings-catalog.js') : root.CatPlaySettingsCatalog;
  const MAX_PROPS = 64;
  const MAX_PROPS_JSON = 32768;
  const MAX_STATUS_JSON = 16384;
  const MAX_WRITE_RESPONSE = 1024;
  const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
  const TOKEN = /^\P{Cc}*$/u;
  const INT = /^[+-]?[0-9]+$/;
  const utf8Length = (s) => new TextEncoder().encode(s).length;
  const fail = () => { throw new Error('Invalid property response'); };
  // `default` is an optional, additive field: older firmware omits it.
  function fields(obj, keys) {
    if (!obj || typeof obj !== 'object' || Array.isArray(obj)) fail();
    const own = Object.keys(obj).filter((key) => key !== 'default');
    if (own.length !== keys.length || own.some((key) => !keys.includes(key))) fail();
  }
  function bound(n, min, max) { return Number.isSafeInteger(n) && n >= min && n <= max; }
  function checkValue(prop, value) {
    if (typeof value !== 'string' || utf8Length(value) > 256 || !TOKEN.test(value)) throw new Error('Invalid value');
    if (prop.type === 'bool') {
      if (!['true', 'false', '1', '0'].includes(value)) throw new Error('Invalid boolean');
      return (value === 'true' || value === '1') ? 'true' : 'false';
    }
    if (prop.type === 'enum') {
      if (!prop.values.includes(value)) throw new Error('Invalid enum');
      return value;
    }
    if (prop.type === 'int') {
      if (!INT.test(value) || !bound(Number(value), prop.min, prop.max)) throw new Error('Invalid integer range');
      return String(Number(value));
    }
    if (utf8Length(value) < prop.min_len || utf8Length(value) > prop.max_len) throw new Error('Invalid text length');
    return value;
  }
  function validateProps(raw) {
    if (typeof raw !== 'string' || raw.length > MAX_PROPS_JSON) fail();
    let list;
    try { list = JSON.parse(raw); } catch { fail(); }
    if (!Array.isArray(list) || list.length > MAX_PROPS) fail();
    const seen = new Set();
    return list.map((p) => {
      if (!p || typeof p !== 'object' || typeof p.name !== 'string' || !NAME.test(p.name) || seen.has(p.name)) fail();
      seen.add(p.name);
      if (p.type === 'bool') {
        fields(p, ['name', 'value', 'type']);
      } else if (p.type === 'enum') {
        fields(p, ['name', 'value', 'type', 'values']);
        if (!Array.isArray(p.values) || p.values.length === 0 || p.values.length > 32 ||
            p.values.some((v) => typeof v !== 'string' || !v || utf8Length(v) > 64 || !TOKEN.test(v)) ||
            new Set(p.values).size !== p.values.length) fail();
      } else if (p.type === 'int') {
        fields(p, ['name', 'value', 'type', 'min', 'max']);
        if (!bound(p.min, -2147483648, 2147483647) || !bound(p.max, p.min, 2147483647)) fail();
      } else if (p.type === 'string') {
        fields(p, ['name', 'value', 'type', 'min_len', 'max_len']);
        if (!bound(p.min_len, 0, 256) || !bound(p.max_len, p.min_len, 256)) fail();
      } else fail();
      try {
        const checked = { ...p, value: checkValue(p, p.value) };
        if (Object.hasOwn(p, 'default')) checked.default = checkValue(p, p.default);
        return checked;
      } catch { fail(); }
    });
  }
  function endpoint(name) {
    if (typeof name !== 'string' || !NAME.test(name)) fail();
    return '/prop/' + encodeURIComponent(name);
  }
  function makeControl(doc, p) {
    let element;
    if (p.type === 'bool' || p.type === 'enum') {
      element = doc.createElement('select');
      const choices = p.type === 'bool' ? ['true', 'false'] : p.values;
      for (const value of choices) {
        const option = doc.createElement('option');
        option.value = value;
        option.textContent = p.type === 'bool' ? (value === 'true' ? 'Enabled' : 'Disabled') : value;
        element.append(option);
      }
      element.value = checkValue(p, p.value);
    } else {
      element = doc.createElement('input');
      element.type = p.type === 'int' ? 'number' : 'text';
      element.value = p.value;
      if (p.type === 'int') {
        element.min = String(p.min);
        element.max = String(p.max);
        element.step = '1';
      } else {
        element.maxLength = p.max_len;
        element.minLength = p.min_len;
      }
    }
    return element;
  }
  function displayName(key) {
    const acronyms = { ssh: 'SSH', usb: 'USB', fps: 'FPS', wifi: 'Wi-Fi', ip: 'IP', ssid: 'SSID', bt: 'BT' };
    return key.split(/[._-]+/).map((part) => (Object.hasOwn(acronyms, part.toLowerCase()) ? acronyms[part.toLowerCase()] : null) ||
      part.charAt(0).toUpperCase() + part.slice(1)).join(' ');
  }
  const boolWord = (prop, value) => (prop.type === 'bool' ? (value === 'true' ? 'Enabled' : 'Disabled') : value);
  function renderProps(props, doc, save, onChange, onSaved) {
    const area = doc.getElementById('settings');
    area.replaceChildren();
    if (props.length === 0) {
      const empty = doc.createElement('p');
      empty.textContent = 'No properties are configured on this firmware image.';
      area.append(empty);
      return;
    }
    const grouped = props.some((p) => catalog.known(p.name));
    let lastGroup = null;
    for (const prop of grouped ? catalog.arrange(props) : props) {
      const meta = catalog.known(prop.name) ? catalog.KEYS[prop.name] : null;
      if (grouped && catalog.groupOf(prop.name) !== lastGroup) {
        lastGroup = catalog.groupOf(prop.name);
        const group = catalog.GROUPS.find((g) => g.id === lastGroup);
        const head = doc.createElement('div');
        head.className = 'group-head';
        const title = doc.createElement('h3');
        title.textContent = group.title;
        const note = doc.createElement('p');
        note.className = 'micro';
        note.textContent = group.note;
        head.append(title, note);
        area.append(head);
      }
      const form = doc.createElement('form');
      form.className = 'setting';
      form.propertyName = prop.name;
      const name = doc.createElement('label');
      name.className = 'setting-name';
      const friendly = doc.createElement('span');
      friendly.className = 'setting-friendly';
      friendly.textContent = meta ? meta.label : displayName(prop.name);
      const key = doc.createElement('small');
      key.className = 'setting-key';
      key.textContent = prop.name;
      name.append(friendly, key);
      const field = makeControl(doc, prop);
      field.id = 'prop-' + prop.name;
      name.htmlFor = field.id;
      const button = doc.createElement('button');
      button.type = 'submit';
      button.textContent = 'Save';
      const message = doc.createElement('span');
      message.className = 'setting-result';
      message.setAttribute('role', 'status');
      form.append(name, field, button, message);
      // Extra explanation goes after the four core elements so they keep their positions.
      if (meta) {
        const help = doc.createElement('p');
        help.className = 'setting-help micro';
        help.textContent = `${meta.help} ${meta.when}`;
        form.append(help);
      }
      const hasDefault = Object.hasOwn(prop, 'default');
      const defaults = doc.createElement('p');
      defaults.className = 'setting-default micro';
      defaults.textContent = hasDefault ? `Device default: ${boolWord(prop, prop.default)}` : 'Default not reported by this firmware.';
      form.append(defaults);
      if (hasDefault) {
        const restore = doc.createElement('button');
        restore.type = 'button';
        restore.className = 'ghost setting-restore';
        restore.textContent = 'Use default';
        restore.addEventListener('click', () => {
          if (field.disabled) return;
          field.value = prop.default;
          updateDirty(); // Still needs Save: nothing is written from here.
          message.textContent = 'Default selected. Select Save to apply it.';
        });
        form.append(restore);
      }
      area.append(form);
      // Saved non-default needs a reported default; a missing default is never guessed.
      form.isNonDefault = () => hasDefault && prop.value !== prop.default;
      const updateDirty = () => {
        const dirty = field.value !== prop.value;
        form.className = dirty ? 'setting is-dirty' : 'setting';
        button.textContent = dirty ? 'Save change' : 'Save';
        if (onChange) onChange();
      };
      field.addEventListener('input', updateDirty);
      field.addEventListener('change', updateDirty);
      form.addEventListener('submit', async (ev) => {
        ev.preventDefault();
        if (button.disabled) return;
        let value;
        try { value = checkValue(prop, field.value); }
        catch { message.textContent = 'Invalid setting value'; return; }
        if (value === prop.value) { message.textContent = 'Already saved'; updateDirty(); return; }
        button.disabled = true;
        field.disabled = true;
        message.textContent = 'Saving…';
        try {
          const actual = await save(prop, value);
          field.value = actual;
          prop.value = actual;
          message.textContent = 'Saved';
          if (onSaved) onSaved();
        } catch (error) {
          field.value = prop.value;
          message.textContent = error?.httpStatus === 409
            ? 'Setting was not saved. Recovery mode cannot persist changes.'
            : 'Save unconfirmed; displayed value reverted. Reload to verify.';
        } finally {
          field.disabled = false;
          button.disabled = false;
          updateDirty();
        }
      });
    }
  }
  // Fixed same-origin URLs; no redirects, credentials from another origin,
  // cross-origin URL input or automatic writes.
  function init(doc, transport = root.fetch, statusApi = root.CatPlayStatus, clocks = root) {
    const settingsMsg = doc.getElementById('settingsMessage');
    const statusMsg = doc.getElementById('statusMessage');
    const filterInput = doc.getElementById('settingsFilter');
    const changedOnly = doc.getElementById('changedOnly');
    const dirtySummary = doc.getElementById('settingsDirtyCount');
    const prefs = root.CatPlayPrefs;
    let knownProps = null;
    let currentProps = null;
    let lastSnapshot = null;
    const shareProps = () => { if (prefs) prefs.setDevice(currentProps); };
    let statusStale = false;
    const guide = () => root.CatPlayTroubleshoot?.render(lastSnapshot, doc, prefs ? prefs.deviceValue : undefined, statusStale);
    let pendingDiscard = false;
    let pendingWrites = 0;
    function forms() { return Array.from(doc.getElementById('settings').children).filter((item) => item.className?.startsWith('setting')); }
    function dirtyCount() { return forms().filter((form) => form.className.includes('is-dirty')).length; }
    const isChanged = (form) => form.className.includes('is-dirty') || Boolean(form.isNonDefault?.());
    const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`;
    function applyFilter() {
      if (knownProps === null) return;
      const term = String(filterInput.value || '').trim().toLowerCase();
      const all = forms();
      let visible = 0;
      for (const form of all) {
        form.hidden = Boolean((term && !form.propertyName.toLowerCase().includes(term)) || (changedOnly.checked && !isChanged(form)));
        if (!form.hidden) visible++;
      }
      const changed = all.filter(isChanged).length;
      const empty = doc.getElementById('settingsEmpty');
      empty.hidden = !(knownProps > 0 && visible === 0);
      empty.textContent = changedOnly.checked
        ? (term ? 'No changed settings match this search. Clear the search or turn off Changes only.'
          : 'No settings have unsaved edits or saved values that differ from the reported default.')
        : 'No settings match this search.';
      settingsMsg.textContent = term || changedOnly.checked
        ? `${visible} of ${knownProps} settings match (${plural(changed, 'changed setting')} in total)`
        : `${plural(knownProps, 'setting')} available`;
    }
    function updateChanges() {
      const unsaved = dirtyCount();
      const nonDefault = forms().filter((form) => !form.className.includes('is-dirty') && form.isNonDefault?.()).length;
      dirtySummary.textContent = (unsaved ? `${plural(unsaved, 'unsaved change')}` : 'No unsaved changes') +
        `; ${nonDefault} saved ${nonDefault === 1 ? 'value differs' : 'values differ'} from the reported default`;
      pendingDiscard = false;
      applyFilter();
    }
    const fetcher = async (url, method, body, limit) => {
      const options = { method, cache: 'no-store', credentials: 'same-origin', redirect: 'error' };
      if (body !== undefined) {
        options.body = body;
        options.headers = { 'Content-Type': 'text/plain; charset=utf-8' };
      }
      const controller = new AbortController();
      options.signal = controller.signal;
      const timer = setTimeout(() => controller.abort(), 4000);
      try {
        const response = await transport(url, options);
        requireOk(response, url === '/api/v1/status' ? 'status' : undefined);
        const result = await response.text();
        if (utf8Length(result) > limit) throw new Error('Oversized response');
        return { raw: result, now: responseNow(response) };
      } finally { clearTimeout(timer); }
    };
    async function save(prop, value) {
      pendingWrites++;
      try {
        const { raw } = await fetcher(endpoint(prop.name), 'PUT', value, MAX_WRITE_RESPONSE);
        return checkValue(prop, raw);
      } finally { pendingWrites--; }
    }
    let loadingSettings = false;
    async function loadSettings() {
      if (loadingSettings || pendingWrites) return;
      loadingSettings = true;
      const editor = doc.getElementById('settingsEditor');
      editor.inert = true;
      settingsMsg.textContent = 'Loading settings…';
      try {
        const { raw } = await fetcher('/props', 'GET', undefined, MAX_PROPS_JSON);
        const props = validateProps(raw);
        knownProps = props.length;
        editor.hidden = false;
        doc.getElementById('settingsLocked').hidden = true;
        currentProps = props;
        renderProps(props, doc, save, updateChanges, () => { shareProps(); guide(); });
        shareProps(); guide();
        filterInput.disabled = props.length === 0;
        changedOnly.disabled = props.length === 0;
        updateChanges();
      } catch (error) {
        doc.getElementById('settings').replaceChildren();
        knownProps = null;
        currentProps = null; guide();
        if (prefs) prefs.keepDevice(); // Unreadable props: keep earlier confirmed limits; never invent new ones.
        editor.hidden = true;
        doc.getElementById('settingsLocked').hidden = error?.httpStatus !== 403;
        filterInput.disabled = true;
        changedOnly.disabled = true;
        dirtySummary.textContent = 'No unsaved changes';
        doc.getElementById('settingsEmpty').hidden = true;
        pendingDiscard = false;
        settingsMsg.textContent = error?.httpStatus === 403
          ? 'Settings unavailable (403). The device denied access to local properties.'
          : unavailable('Settings', error, 'The device could not load its properties. Reload settings to retry.');
      } finally { loadingSettings = false; editor.inert = false; }
    }
    const recordActivity = root.CatPlayActivity?.createHistory?.(doc);
    let loadingStatus = false;
    // The status report turns stale on a timer that does not depend on polling,
    // so a pause, a long cadence or a hidden tab cannot pass an old report off as
    // live. The report stays on screen, labelled. Remaining life is measured on
    // the device clock (response Date header minus captured_at).
    const maxAge = root.CatPlayStatus?.FRESH_MS ?? 60000;
    const localNow = typeof clocks.now === 'function' ? () => clocks.now() : () => Date.now();
    const timerApi = typeof clocks.setTimeout === 'function' ? clocks : root;
    // Feed every status consumer. Identifiers and the activity recorder only
    // ever see a current snapshot.
    function share(snapshot, stale) {
      lastSnapshot = snapshot;
      statusStale = stale;
      guide();
      if (root.CatPlayOverview?.render) root.CatPlayOverview.render(snapshot, doc, stale);
      root.CatPlayDeepToolsSession?.status(snapshot, stale);
      root.CatPlayAudioNegotiationSession?.status(snapshot, stale);
      root.CatPlayPhoneIdentifiersSession?.status(stale ? null : snapshot);
      if (root.CatPlayDeviceFeatures?.status) root.CatPlayDeviceFeatures.status(snapshot, doc, stale);
    }
    const held = holder(localNow, timerApi, maxAge, (stale, first) => {
      flag(doc.getElementById('report'), stale);
      if (stale === null) return;
      if (first) {
        share(lastSnapshot, true);
        if (recordActivity) recordActivity(null);
        doc.getElementById('freshness').textContent = 'Stale';
      }
      doc.getElementById('age').textContent = stale.slice(0, stale.indexOf(')') + 1);
      doc.getElementById('statusBadge').textContent = 'Status stale';
      statusMsg.textContent = stale;
    });
    function clearStatus(label, message) {
      held.reset();
      doc.getElementById('report').hidden = true;
      share(null, false);
      if (recordActivity) recordActivity(null);
      doc.getElementById('statusBadge').textContent = label;
      statusMsg.textContent = message;
    }
    async function loadStatus() {
      if (loadingStatus) return;
      loadingStatus = true;
      try {
        if (!statusApi) throw new Error('Status client missing');
        const { raw, now } = await fetcher('/api/v1/status', 'GET', undefined, MAX_STATUS_JSON);
        const snapshot = statusApi.validateSnapshot(raw);
        const capturedAt = Date.parse(snapshot.captured_at);
        requireFresh(capturedAt, now, Infinity);
        remember('status', raw, capturedAt, now, localNow());
        statusApi.render(snapshot, doc, now);
        const current = now - capturedAt <= maxAge;
        share(snapshot, !current);
        if (recordActivity && current) recordActivity(snapshot);
        statusMsg.textContent = 'Connected to status service';
        held.live(capturedAt, now);
      } catch (error) {
        const message = unavailable('Live status', error, 'The device has no current status snapshot. Refresh to retry.');
        if (error?.httpStatus === 403 || !held.mark(message)) {
          clearStatus(error?.freshness === 'stale' ? 'Status stale' : 'Status unavailable', message);
        }
      } finally { loadingStatus = false; }
    }
    // A hidden tab may delay timers. On return, mark a report that outlived its
    // deadline, then refresh unless the user paused auto refresh.
    if (typeof doc.addEventListener === 'function') doc.addEventListener('visibilitychange', () => {
      if (doc.hidden === true) return;
      held.check();
      if (!(prefs && prefs.isPaused())) void loadStatus();
    });
    filterInput.addEventListener('input', applyFilter);
    changedOnly.addEventListener('change', applyFilter);
    doc.getElementById('reloadSettings').addEventListener('click', () => {
      if (pendingWrites) {
        settingsMsg.textContent = 'Wait for the current save to finish before reloading settings.';
        return;
      }
      if (dirtyCount() > 0 && !pendingDiscard) {
        pendingDiscard = true;
        settingsMsg.textContent = 'Unsaved changes. Select Reload settings again to discard your edits.';
        return;
      }
      pendingDiscard = false;
      void loadSettings();
    });
    doc.getElementById('reloadStatus').addEventListener('click', () => { void loadStatus(); });
    doc.getElementById('refreshAll').addEventListener('click', () => {
      void loadStatus();
      // The optional diagnostics modules own their own GET-only refreshes.
      for (const id of [
        'reloadSystemDiagnostics','reloadHeadunitDiagnostics','reloadNowPlaying',
        'reloadBtMetrics','reloadUnknownProtocol',
        'reloadWifi','reloadFirmware','reloadDeviceEvents','reloadActions',
        'reloadUsbDeep','reloadAudioDeep','reloadHealthDeep','reloadRecoveryDeep','reloadPhonesDeep',
      ]) {
        const button = doc.getElementById(id);
        if (typeof button.click === 'function') button.click();
      }
    });
    void loadSettings();
    void loadStatus();
    // Cadence and pause come from browser-local preferences; manual refresh is unaffected.
    let timer = null;
    const tick = () => { if (doc.hidden !== true) void loadStatus(); };
    function schedule() {
      if (timer !== null) clocks.clearInterval(timer);
      const every = prefs ? prefs.refreshMs() : 6000;
      timer = every === null ? null : clocks.setInterval(tick, every);
    }
    schedule();
    const unsubscribe = prefs ? prefs.onChange(schedule) : () => {};
    return { loadSettings, loadStatus, save, stop: () => { held.reset(); unsubscribe(); if (timer !== null) clocks.clearInterval(timer); timer = null; } };
  }
  const api = { validateProps, checkValue, endpoint, makeControl, renderProps, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  if (typeof document !== 'undefined' && document.getElementById('settings')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
