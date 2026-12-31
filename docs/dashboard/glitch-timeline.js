/* One tab-local time axis for observed session, Wi-Fi and PCM counter changes.
 * RAM only. It fetches nothing: other modules hand it the readings they already
 * validated. Unknown counters stay unknown and never become zero. */
(function (root) {
  'use strict';
  const MAX_EVENTS = 128;
  const CATEGORIES = Object.freeze({ session: 'Session', wifi: 'Wi-Fi', audio: 'Audio' });
  const count = (value) => (Number.isSafeInteger(value) && value >= 0 ? value : null);
  function createTimeline(doc, now = Date.now, prefs = root.CatPlayPrefs) {
    const events = []; // newest first
    const list = doc.getElementById('glitchList');
    const total = doc.getElementById('glitchCount');
    const empty = doc.getElementById('glitchEmpty');
    const filter = doc.getElementById('glitchFilter');
    const clearButton = doc.getElementById('glitchClear');
    let wifiLast = null;
    let audioLast = null;
    const settings = () => prefs?.get?.() || { history: true, historyMax: MAX_EVENTS };
    const enabled = () => settings().history !== false;
    const limit = () => Math.min(MAX_EVENTS, settings().historyMax || MAX_EVENTS);
    function paint() {
      const chosen = filter.value || 'all';
      const shown = events.filter((e) => chosen === 'all' || e.category === chosen);
      list.replaceChildren();
      for (const event of shown) {
        const item = doc.createElement('li');
        const time = doc.createElement('time');
        time.textContent = event.time;
        const description = doc.createElement('span');
        description.textContent = `${CATEGORIES[event.category]} · ${event.text}`;
        item.append(time, description);
        list.append(item);
      }
      total.textContent = `${shown.length === events.length ? '' : `${shown.length} of `}${events.length} event${events.length === 1 ? '' : 's'}`;
      empty.hidden = shown.length > 0;
      empty.textContent = !enabled() ? 'Tab activity history is turned off.'
        : events.length ? 'No observed events in this category.' : 'No observed events yet.';
    }
    function add(category, text, time = new Date(now()).toISOString()) {
      events.unshift({ time, category, text });
      // Stable sort: equal instants keep the newest insertion first.
      events.sort((a, b) => Date.parse(b.time) - Date.parse(a.time));
      if (events.length > limit()) events.length = limit();
      paint();
    }
    function session(event) {
      if (enabled() && event) add('session', event.text, event.time);
    }
    // A repeated device sample stamp is the same reading, not a new observation.
    function wifi(data) {
      if (!enabled() || !data || doc.hidden === true) return;
      if (wifiLast && data.sampled_at === wifiLast.sampled) return;
      const at = new Date(now()).toISOString();
      const next = { sampled: data.sampled_at, at, state: data.state, disconnects: count(data.disconnects) };
      const changes = [];
      if (wifiLast) {
        if (next.state !== wifiLast.state) changes.push(`Radio state changed from ${wifiLast.state} to ${next.state}`);
        // A counter that went down was reset: it only starts a new baseline.
        const before = wifiLast.disconnects;
        if (before !== null && next.disconnects !== null && next.disconnects > before) {
          const delta = next.disconnects - before;
          changes.push(`${delta} more station disconnect${delta === 1 ? '' : 's'} (counter ${before} to ${next.disconnects})`);
        }
      }
      const since = wifiLast?.at;
      wifiLast = next;
      if (changes.length) add('wifi', `${changes.join('; ')} since the reading at ${since}`, at);
    }
    function audio(data) {
      if (!enabled() || !data || doc.hidden === true) return;
      if (audioLast && data.sampled_at === audioLast.sampled) return;
      const at = new Date(now()).toISOString();
      const next = { sampled: data.sampled_at, at, underruns: count(data.underruns), overruns: count(data.overruns) };
      const changes = [];
      if (audioLast) {
        for (const [key, word] of [['underruns', 'underrun'], ['overruns', 'overrun']]) {
          const before = audioLast[key];
          if (before === null || next[key] === null || next[key] <= before) continue;
          const delta = next[key] - before;
          changes.push(`${delta} more PCM ${word}${delta === 1 ? '' : 's'} (counter ${before} to ${next[key]})`);
        }
      }
      const since = audioLast?.at;
      audioLast = next;
      if (changes.length) add('audio', `${changes.join('; ')} since the reading at ${since}`, at);
    }
    // A failed read ends the comparison: the source may have restarted unseen.
    function wifiUnavailable() { wifiLast = null; }
    function audioUnavailable() { audioLast = null; }
    function clear(category) {
      if (category) {
        for (let i = events.length - 1; i >= 0; i--) if (events[i].category === category) events.splice(i, 1);
      } else {
        events.length = 0;
        wifiLast = null;
        audioLast = null;
      }
      paint();
    }
    prefs?.onChange?.(() => {
      if (!enabled()) return clear();
      if (events.length > limit()) events.length = limit();
      paint();
    });
    filter.addEventListener('change', paint);
    clearButton.addEventListener('click', () => clear());
    paint();
    return { session, wifi, wifiUnavailable, audio, audioUnavailable, clear, events };
  }
  const api = { createTimeline, MAX_EVENTS };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayGlitchTimeline = api;
  if (typeof document !== 'undefined' && document.getElementById('glitchList')) {
    root.CatPlayGlitchTimelineSession = createTimeline(document);
  }
})(typeof window === 'undefined' ? globalThis : window);
