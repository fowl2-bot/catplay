/* Bounded browser-observed flight recorder. This is not the device's event
 * history: it only sees snapshots while this page is open. */
(function (root) {
  'use strict';
  const NAMES = ['Engine', 'USB', 'Phone', 'Display'];
  const MAX_EVENTS = 128;
  function csvCell(value) {
    // Quoting every field also prevents accidental spreadsheet formula execution.
    const s = String(value).replace(/^[=+@\-\t\r]/, (c) => `'${c}`);
    return `"${s.replaceAll('"', '""')}"`;
  }
  function csv(events) {
    return 'Time,Type,Observation\r\n' + events.map((e) =>
      [e.time, e.type, e.text].map(csvCell).join(',')).join('\r\n') + '\r\n';
  }
  function createHistory(doc, now = Date.now, download = null, prefs = root.CatPlayPrefs) {
    let previous;
    const settings = () => prefs?.get?.() || { history: true, historyMax: MAX_EVENTS };
    const events = [];
    const area = doc.getElementById('activityList');
    const count = doc.getElementById('activityCount');
    const filter = doc.getElementById('activityFilter');
    const exportButton = doc.getElementById('activityExport');
    const clearButton = doc.getElementById('activityClear');
    const visible = () => events.filter((e) => !filter?.value || filter.value === 'all' || filter.value === e.type);
    const paint = () => {
      area.replaceChildren();
      for (const event of visible()) {
        const item = doc.createElement('li');
        const time = doc.createElement('time');
        time.textContent = event.time;
        const description = doc.createElement('span');
        description.textContent = event.text;
        item.append(time, description);
        area.append(item);
      }
      count.textContent = `${visible().length === events.length ? '' : `${visible().length} of `}${events.length} event${events.length === 1 ? '' : 's'}`;
      if (exportButton) exportButton.disabled = events.length === 0;
    };
    function update(snapshot) {
      if (settings().history === false) return events;
      const stages = snapshot ? root.CatPlayOverview.plan(snapshot).stages.map((item) => item.label) : null;
      const key = stages ? stages.join('|') : 'unavailable';
      if (previous?.key === key) return events;
      let text;
      let type = 'connection';
      if (previous === undefined) { text = stages ? 'First fresh snapshot observed' : 'Status feed unavailable'; type = 'feed'; }
      else if (stages === null) { text = 'Status feed unavailable'; type = 'feed'; }
      else if (previous.stages === null) { text = 'Status feed restored'; type = 'feed'; }
      else {
        const changed = [];
        for (let i = 0; i < stages.length; i++) {
          if (stages[i] !== previous.stages[i]) changed.push(`${NAMES[i]}: ${previous.stages[i]} → ${stages[i]}`);
        }
        text = changed.slice(0, 2).join(' · ') + (changed.length > 2 ? ` · ${changed.length - 2} more` : '');
      }
      previous = { key, stages };
      if (!text) return events;
      const instant = new Date(now());
      events.unshift({ time: instant.toISOString(), type, text });
      if (events.length > settings().historyMax) events.length = settings().historyMax;
      root.CatPlayGlitchTimelineSession?.session(events[0]);
      paint();
      return events;
    }
    // Tab history preferences: off clears the list and the baseline; a smaller size trims it.
    prefs?.onChange?.(() => {
      const s = settings();
      if (s.history === false) { events.length = 0; previous = undefined; paint(); }
      else if (events.length > s.historyMax) { events.length = s.historyMax; paint(); }
    });
    if (filter?.addEventListener) filter.addEventListener('change', paint);
    if (clearButton?.addEventListener) clearButton.addEventListener('click', () => {
      events.length = 0;
      previous = undefined; // A subsequent read is a new baseline.
      root.CatPlayGlitchTimelineSession?.clear('session');
      paint();
    });
    if (exportButton?.addEventListener) exportButton.addEventListener('click', () => {
      if (!events.length) return;
      if (download) return download(csv(visible()));
      const blob = new Blob([csv(visible())], { type: 'text/csv;charset=utf-8' });
      const url = URL.createObjectURL(blob);
      try {
        const link = doc.createElement('a');
        link.href = url;
        link.download = 'catplay-tab-events.csv';
        doc.body.append(link);
        link.click();
        link.remove();
      } finally { setTimeout(() => URL.revokeObjectURL(url), 2000); }
    });
    paint();
    return update;
  }
  const api = { createHistory, csv, MAX_EVENTS };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayActivity = api;
})(typeof window === 'undefined' ? globalThis : window);
