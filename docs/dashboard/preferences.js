/* Dashboard preferences.
 *  - Browser-local choices (visible panels, auto-refresh pause and cadence,
 *    tab history) kept in localStorage under one small versioned key. They hold
 *    no device, phone or network identifiers and are never exported.
 *  - Device feature limits read from GET /props (allow_phone_identifiers,
 *    allow_log_export, allow_quick_actions). A key the firmware does not offer
 *    means "allowed", which keeps older firmware working. These limit local
 *    features; they are not admin authentication.
 * Core status, recovery, settings and navigation can never be hidden. */
(function (root) {
  'use strict';
  const STORAGE_KEY = 'catplay.dashboard.prefs.v1';
  const PANELS = Object.freeze([
    { id: 'usb', label: 'USB microscope' }, { id: 'audio', label: 'Audio cockpit' },
    { id: 'wifi', label: 'Wi-Fi diagnostics' }, { id: 'health', label: 'Device health' },
    { id: 'phones', label: 'Phone session' }, { id: 'recorder', label: 'Connection flight recorder' },
    { id: 'actions', label: 'Quick actions' }, { id: 'headunit', label: 'Head-unit capabilities' },
    { id: 'firmware', label: 'Firmware and build' }, { id: 'system', label: 'System diagnostics' },
  ]);
  const CADENCES = Object.freeze([3, 6, 15, 30, 60]);
  const HISTORY_SIZES = Object.freeze([32, 64, 128]);
  const DEFAULTS = Object.freeze({ hidden: [], paused: false, refreshSeconds: 6, history: true, historyMax: 128, show_protocol_notes: true });
  const FEATURES = Object.freeze({
    phone_identifiers: { prop: 'allow_phone_identifiers', label: 'Phone identifiers' },
    log_export: { prop: 'allow_log_export', label: 'Device log access' },
    quick_actions: { prop: 'allow_quick_actions', label: 'Quick actions' },
  });
  const panelIds = PANELS.map((p) => p.id);
  function clean(raw) {
    const out = { ...DEFAULTS, hidden: [] };
    if (!raw || typeof raw !== 'object' || Array.isArray(raw) || raw.v !== 1) return out;
    if (Array.isArray(raw.hidden)) out.hidden = panelIds.filter((id) => raw.hidden.includes(id));
    if (typeof raw.paused === 'boolean') out.paused = raw.paused;
    if (CADENCES.includes(raw.refreshSeconds)) out.refreshSeconds = raw.refreshSeconds;
    if (typeof raw.history === 'boolean') out.history = raw.history;
    if (HISTORY_SIZES.includes(raw.historyMax)) out.historyMax = raw.historyMax;
    if (typeof raw.show_protocol_notes === 'boolean') out.show_protocol_notes = raw.show_protocol_notes;
    return out;
  }
  function create(storage) {
    let state = DEFAULTS;
    let device = null; // null: /props unavailable or not read. Otherwise name -> 'true'|'false'.
    let storageOk = true;
    let settled = false; // true once a /props read has finished, successfully or not
    const listeners = new Set();
    try { state = clean(JSON.parse(storage.getItem(STORAGE_KEY))); } catch { state = clean(null); }
    const emit = () => { for (const fn of Array.from(listeners)) { try { fn(state); } catch { /* one listener must not block others */ } } };
    function persist() {
      try { storage.setItem(STORAGE_KEY, JSON.stringify({ v: 1, ...state })); storageOk = true; } catch { storageOk = false; }
    }
    return {
      get: () => state,
      persisted: () => storageOk,
      set(patch) { state = clean({ v: 1, ...state, ...patch }); persist(); emit(); return state; },
      reset() { state = clean(null); persist(); emit(); return state; },
      onChange(fn) { listeners.add(fn); return () => listeners.delete(fn); },
      refreshMs: () => (state.paused ? null : state.refreshSeconds * 1000),
      isPaused: () => state.paused,
      /* props: validated array from GET /props, or null when unavailable. */
      setDevice(props) {
        device = props === null ? null : Object.fromEntries(props.filter((p) => p.type === 'bool').map((p) => [p.name, p.value]));
        settled = true;
        emit();
      },
      /* A /props reload failed. Values confirmed earlier are kept, so a transient
       * error cannot re-enable a feature the device said is off. With no earlier
       * confirmation nothing is known and nothing is blocked. */
      keepDevice() { settled = true; emit(); },
      isSettled: () => settled,
      deviceValue: (name) => (device !== null && Object.hasOwn(device, name) ? device[name] : null),
      offered: (feature) => device !== null && Object.hasOwn(device, FEATURES[feature].prop),
      allowed(feature) { return !(device !== null && device[FEATURES[feature].prop] === 'false'); },
      blockedMessage(feature) {
        if (this.allowed(feature)) return null;
        const f = FEATURES[feature];
        return `${f.label} is turned off by the device setting ${f.prop}. This limits a local feature and is not admin authentication.`;
      },
    };
  }
  function safeStorage() { try { return root.localStorage || { getItem: () => null, setItem: () => { throw new Error('no storage'); } }; } catch { return { getItem: () => null, setItem: () => { throw new Error('no storage'); } }; } }
  /* Builds the preferences UI inside #dashboardPrefs and applies panel visibility. */
  function bind(store, doc) {
    const host = doc.getElementById('dashboardPrefs');
    const msg = doc.getElementById('dashboardPrefsMessage');
    const refreshState = doc.getElementById('refreshState');
    const mk = (tag, props = {}, kids = []) => { const e = doc.createElement(tag); Object.assign(e, props); e.append(...kids); return e; };
    const controls = {};
    function applyPanels() {
      const hidden = store.get().hidden;
      for (const id of panelIds) {
        const section = doc.getElementById(id);
        if (section) section.hidden = hidden.includes(id);
        const link = doc.querySelector?.(`.section-nav a[href="#${id}"]`);
        if (link) link.hidden = hidden.includes(id);
      }
    }
    function describe() {
      const s = store.get();
      if (refreshState) refreshState.textContent = s.paused
        ? 'Auto refresh paused. Use Refresh all for a current reading; old data still expires.'
        : `Auto refresh every ${s.refreshSeconds} s while this tab is visible.`;
    }
    function sync() {
      const s = store.get();
      applyPanels(); describe();
      for (const note of doc.querySelectorAll?.('.protocol-note') ?? []) note.hidden = !s.show_protocol_notes;
      if (!host) return;
      controls.paused.checked = s.paused;
      controls.cadence.value = String(s.refreshSeconds);
      controls.cadence.disabled = s.paused;
      controls.history.checked = s.history;
      controls.historyMax.value = String(s.historyMax);
      controls.historyMax.disabled = !s.history;
      controls.notes.checked = s.show_protocol_notes;
      for (const id of panelIds) controls['panel-' + id].checked = !s.hidden.includes(id);
      if (!store.persisted()) msg.textContent = 'This browser would not save preferences. Changes last until the page closes.';
    }
    if (host) {
      const check = (id, text) => { const input = mk('input', { type: 'checkbox', id }); return [input, mk('label', { htmlFor: id }, [text])]; };
      const row = (kids) => mk('div', { className: 'feature-controls' }, kids);
      const [paused, pausedLabel] = check('pref-paused', 'Pause auto refresh');
      const cadence = mk('select', { id: 'pref-cadence' }, CADENCES.map((n) => mk('option', { value: String(n), textContent: `${n} s` })));
      const [history, historyLabel] = check('pref-history', 'Record tab activity');
      const historyMax = mk('select', { id: 'pref-history-max' }, HISTORY_SIZES.map((n) => mk('option', { value: String(n), textContent: `${n} events` })));
      const [notes, notesLabel] = check('pref-protocol-notes', 'Show protocol notes');
      Object.assign(controls, { paused, cadence, history, historyMax, notes });
      notes.addEventListener('change', () => { store.set({ show_protocol_notes: notes.checked }); msg.textContent = `Protocol notes ${notes.checked ? 'shown' : 'hidden'}.`; });
      paused.addEventListener('change', () => { store.set({ paused: paused.checked }); msg.textContent = paused.checked ? 'Auto refresh paused.' : 'Auto refresh resumed.'; });
      cadence.addEventListener('change', () => { store.set({ refreshSeconds: Number(cadence.value) }); msg.textContent = `Auto refresh every ${cadence.value} s.`; });
      history.addEventListener('change', () => { store.set({ history: history.checked }); msg.textContent = history.checked ? 'Tab activity is recorded.' : 'Tab activity recording is off and the list was cleared.'; });
      historyMax.addEventListener('change', () => { store.set({ historyMax: Number(historyMax.value) }); msg.textContent = `Keeping up to ${historyMax.value} tab events.`; });
      const widgets = mk('div', { className: 'feature-controls' });
      for (const panel of PANELS) {
        const [box, label] = check('pref-panel-' + panel.id, panel.label);
        controls['panel-' + panel.id] = box;
        box.addEventListener('change', () => {
          const hidden = new Set(store.get().hidden);
          if (box.checked) hidden.delete(panel.id); else hidden.add(panel.id);
          store.set({ hidden: [...hidden] });
          msg.textContent = `${panel.label} ${box.checked ? 'shown' : 'hidden'}.`;
        });
        widgets.append(mk('span', {}, [box, label]));
      }
      const restore = mk('button', { type: 'button', className: 'ghost', id: 'pref-restore', textContent: 'Restore dashboard defaults' });
      restore.addEventListener('click', () => { store.reset(); msg.textContent = 'Dashboard defaults restored.'; });
      host.replaceChildren(
        mk('h3', { textContent: 'This browser' }),
        mk('p', { className: 'micro', textContent: 'These choices are saved only in this browser and change nothing on the device. No phone or device identifiers are stored.' }),
        mk('h4', { textContent: 'Auto refresh' }), row([paused, pausedLabel, mk('label', { htmlFor: 'pref-cadence', textContent: 'Every' }), cadence]),
        mk('p', { className: 'micro', textContent: 'Applies to live status, system diagnostics and a Wi-Fi capture you started. Manual refresh always works. Pause does not keep old data: a status report expires on its own timer and is then shown as stale.' }),
        mk('h4', { textContent: 'Tab activity history' }), row([history, historyLabel, historyMax]),
        mk('p', { className: 'micro', textContent: 'Applies to the recent activity list in this tab only. Turning it off clears the list.' }),
        mk('h4', { textContent: 'Learning' }), row([notes, notesLabel]),
        mk('h4', { textContent: 'Visible panels' }), widgets,
        mk('p', { className: 'micro', textContent: 'Overview, recovery, settings and navigation always stay available. Hidden panels return when you restore defaults.' }),
        mk('p', { className: 'micro', textContent: 'Device limits (allow_phone_identifiers, allow_log_export, allow_quick_actions) come from the device settings. Firmware that does not offer a limit leaves that feature available, and if settings cannot be read, limits confirmed earlier stay in force.' }),
        row([restore]),
      );
    }
    store.onChange(sync);
    sync();
    return { sync };
  }
  const singleton = create(safeStorage());
  const api = { STORAGE_KEY, PANELS, CADENCES, HISTORY_SIZES, DEFAULTS, FEATURES, clean, create, bind, store: singleton };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayPrefs = singleton;
  root.CatPlayPrefsApi = api;
  if (typeof document !== 'undefined' && document.getElementById && document.getElementById('dashboardPrefs')) bind(singleton, document);
})(typeof window === 'undefined' ? globalThis : window);
