/* Guided connection check built only from signals the device really reports:
 * the validated status-v1 snapshot and, when offered, the pause_auto_connect
 * and force_avc properties. Unknown stays unknown; nothing is inferred and
 * nothing is requested or changed from here. */
(function (root) {
  'use strict';
  const overview = typeof module !== 'undefined' && module.exports ? require('./overview.js') : root.CatPlayOverview;
  const STATUS = { good: 'ok', bad: 'problem', pending: 'waiting', muted: 'waiting', unknown: 'unknown' };
  function checks(snapshot, value = () => null) {
    if (!snapshot) return [{ id: 'feed', label: 'Status feed', state: 'problem',
      text: 'No current snapshot. Check dongle power and that this device is on the dongle’s network, then use Refresh all. A missing feed does not show whether the phone is connected.' }];
    const engine = overview.state(snapshot.source.availability, 'engine');
    const usb = overview.state(snapshot.links.car_usb, 'link');
    const phone = overview.state(snapshot.links.phone_session, 'link');
    const display = overview.state([snapshot.displays.main, snapshot.displays.alternate], 'display');
    const list = [
      { id: 'engine', label: 'CatPlay engine', tone: engine.tone, detail: engine.label,
        problem: 'The status source reports unavailable. Restart CatPlay from Quick actions if it is offered, or power-cycle the dongle.' },
      { id: 'usb', label: 'Head-unit USB', tone: usb.tone, detail: usb.label,
        problem: 'Not connected. Check dongle power, the cable and the head-unit USB port.' },
      { id: 'phone', label: 'Phone', tone: phone.tone, detail: phone.label,
        problem: 'Disconnected. Enable CarPlay on the phone and pair it. This page cannot pair a phone.' },
      { id: 'display', label: 'Display', tone: display.tone, detail: display.label,
        problem: 'No active display was observed. Check the head-unit source and wait for negotiation.' },
    ].map((c) => ({ id: c.id, label: c.label, state: STATUS[c.tone],
      text: c.tone === 'good' ? c.detail : c.tone === 'bad' ? `${c.detail}. ${c.problem}` :
        c.tone === 'unknown' ? `${c.detail}. Not reported yet, so it is not treated as working.` : `${c.detail}. ${c.problem}` }));
    const phoneItem = list[2];
    if (value('pause_auto_connect') === 'true' && phoneItem.state !== 'ok') {
      phoneItem.state = 'problem';
      phoneItem.text += ' Auto-connect is paused (pause_auto_connect), so new phones are not admitted. Turn it off in Device settings.';
    }
    const displayItem = list[3];
    if (value('force_avc') === 'true' && displayItem.state !== 'ok') {
      displayItem.text += ' Force AVC video (force_avc) is on. If the head unit does not accept AVC, turn it off and reconnect the head unit.';
    }
    return list;
  }
  function render(snapshot, doc, value, stale = false) {
    const list = doc.getElementById('guidedCheckList');
    const summary = doc.getElementById('guidedCheckSummary');
    if (!list) return [];
    let items = checks(snapshot, value);
    if (stale && snapshot) items = items.map((i) => ({ ...i, state: i.state === 'ok' ? 'unknown' : i.state, text: `Stale reading. ${i.text}` }));
    list.replaceChildren();
    const first = items.findIndex((i) => i.state !== 'ok');
    items.forEach((item, index) => {
      const li = doc.createElement('li');
      li.className = 'guided-' + item.state;
      const strong = doc.createElement('strong');
      strong.textContent = `${item.label}: ${{ ok: 'OK', problem: 'Needs attention', waiting: 'In progress', unknown: 'Unknown' }[item.state]}`;
      const span = doc.createElement('span');
      span.textContent = (index === first ? 'Start here. ' : '') + item.text;
      li.append(strong, span);
      list.append(li);
    });
    if (summary) summary.textContent = first === -1 ? 'All reported stages look good.' : `Next: ${items[first].label}.`;
    return items;
  }
  const api = { checks, render };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayTroubleshoot = api;
})(typeof window === 'undefined' ? globalThis : window);
