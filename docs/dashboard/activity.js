/* Bounded, tab-local status transition history. This is not a vehicle event
 * recorder: it sees only snapshots fetched while this admin tab is open. */
(function (root) {
  'use strict';
  const NAMES = ['Engine', 'USB', 'Phone', 'Display'];
  const MAX_EVENTS = 12;
  function createHistory(doc, now = Date.now) {
    let previous;
    const events = [];
    function update(snapshot) {
      const stages = snapshot ? root.CatPlayOverview.plan(snapshot).stages.map((item) => item.label) : null;
      const key = stages ? stages.join('|') : 'unavailable';
      if (previous?.key === key) return events;
      let text;
      if (previous === undefined) text = stages ? 'First fresh snapshot observed' : 'Status feed unavailable';
      else if (stages === null) text = 'Status feed unavailable';
      else if (previous.stages === null) text = 'Status feed restored';
      else {
        const changed = [];
        for (let i = 0; i < stages.length; i++) {
          if (stages[i] !== previous.stages[i]) changed.push(`${NAMES[i]}: ${previous.stages[i]} → ${stages[i]}`);
        }
        text = changed.slice(0, 2).join(' · ') + (changed.length > 2 ? ` · ${changed.length - 2} more` : '');
      }
      previous = { key, stages };
      if (!text) return events;
      events.unshift({ time: new Date(now()).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }), text });
      if (events.length > MAX_EVENTS) events.length = MAX_EVENTS;
      const area = doc.getElementById('activityList');
      area.replaceChildren();
      for (const event of events) {
        const item = doc.createElement('li');
        const time = doc.createElement('time');
        time.textContent = event.time;
        const description = doc.createElement('span');
        description.textContent = event.text;
        item.append(time, description);
        area.append(item);
      }
      doc.getElementById('activityCount').textContent = `${events.length} event${events.length === 1 ? '' : 's'}`;
      return events;
    }
    return update;
  }
  const api = { createHistory };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayActivity = api;
})(typeof window === 'undefined' ? globalThis : window);
