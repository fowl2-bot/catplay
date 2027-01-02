/* Optional read-only Now Playing card. Polls the same-origin
 * GET /api/v1/media/now-playing summary, validates the bounded response and
 * renders track text only through textContent. No storage, console logging,
 * writes, raw error bodies or HTML sinks. A 403 evicts the card and retained
 * page-memory observation, matching the other dashboard panels. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, unavailable, holder, flag, remember, forget } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL = '/api/v1/media/now-playing';
  const KEY = 'now_playing';
  const MAX_RESPONSE = 2048;
  const MAX_TEXT = 256;
  const MAX_AGE = 15000;
  const POLL_MS = 5000;
  const TIMEOUT_MS = 4000;
  const STATUSES = ['playing', 'paused', 'stopped', 'unknown'];
  const AVAILABLE_KEYS = [
    'available', 'title', 'artist', 'album',
    'duration_ms', 'elapsed_ms', 'playback_status', 'source',
  ];
  const fail = () => { throw new Error('Invalid now playing payload'); };
  const utf8Length = (s) => new TextEncoder().encode(s).length;
  const exact = (obj, keys) => obj && typeof obj === 'object' && !Array.isArray(obj) &&
    Object.keys(obj).length === keys.length && keys.every((key) => Object.hasOwn(obj, key));
  function validText(value) {
    if (typeof value !== 'string' || value.length === 0 || utf8Length(value) > MAX_TEXT) return false;
    if (value !== value.trim()) return false;
    if (typeof value.isWellFormed === 'function' && !value.isWellFormed()) return false;
    for (const ch of value) {
      const code = ch.codePointAt(0);
      if (/\s/u.test(ch) && ch !== ' ') return false;
      if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) return false;
      if ([0x00ad, 0x061c, 0x180e, 0x200b, 0x200e, 0x200f, 0x2028, 0x2029,
        0x202a, 0x202b, 0x202c, 0x202d, 0x202e, 0x2060, 0x2061, 0x2062, 0x2063,
        0x2064, 0x2066, 0x2067, 0x2068, 0x2069, 0x206a, 0x206b, 0x206c, 0x206d,
        0x206e, 0x206f, 0xfeff, 0xfff9, 0xfffa, 0xfffb].includes(code)) return false;
      if (code >= 0xe0000 && code <= 0xe007f) return false;
    }
    return true;
  }
  function validate(raw) {
    if (typeof raw !== 'string' || utf8Length(raw) > MAX_RESPONSE) fail();
    let d;
    try { d = JSON.parse(raw); } catch { fail(); }
    if (!d || typeof d !== 'object' || Array.isArray(d)) fail();
    if (d.available === false) {
      if (!exact(d, ['available'])) fail();
      return { available: false };
    }
    if (d.available !== true || !exact(d, AVAILABLE_KEYS)) fail();
    for (const key of ['title', 'artist', 'album']) {
      if (d[key] !== null && !validText(d[key])) fail();
    }
    for (const key of ['duration_ms', 'elapsed_ms']) {
      const v = d[key];
      if (v !== null && (!Number.isSafeInteger(v) || v < 0 || v > 0xffffffff)) fail();
    }
    if (!STATUSES.includes(d.playback_status) || d.source !== 'iap2') fail();
    return {
      available: true,
      title: d.title,
      artist: d.artist,
      album: d.album,
      duration_ms: d.duration_ms,
      elapsed_ms: d.elapsed_ms,
      playback_status: d.playback_status,
      source: d.source,
    };
  }
  function formatTime(ms) {
    if (!Number.isFinite(ms) || ms < 0) return null;
    const total = Math.floor(ms / 1000);
    return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, '0')}`;
  }
  function formatProgress(elapsedMs, durationMs) {
    const duration = Number.isFinite(durationMs) && durationMs > 0 ? durationMs : null;
    const elapsed = Number.isFinite(elapsedMs) && elapsedMs >= 0 ? elapsedMs : null;
    if (duration === null) {
      return {
        percent: null, elapsedMs: elapsed, durationMs: null,
        text: elapsed === null ? 'Duration unknown' : formatTime(elapsed),
      };
    }
    if (elapsed === null) {
      return { percent: null, elapsedMs: null, durationMs: duration, text: `--:-- / ${formatTime(duration)}` };
    }
    // Older or inconsistent inputs are clamped rather than producing a bar
    // past 100% or a negative time. The firmware already rejects these.
    const clamped = Math.min(elapsed, duration);
    const percent = Math.max(0, Math.min(100, (clamped / duration) * 100));
    return {
      percent, elapsedMs: clamped, durationMs: duration,
      text: `${formatTime(clamped)} / ${formatTime(duration)}`,
    };
  }
  function create(doc, tag, text, className) {
    const el = doc.createElement(tag);
    if (text !== undefined) el.textContent = text;
    if (className) el.className = className;
    return el;
  }
  function render(d, doc) {
    const area = doc.getElementById('nowPlaying');
    area.replaceChildren();
    if (!d.available) return;
    const card = create(doc, 'div', undefined, 'now-playing-track');
    const head = create(doc, 'div', undefined, 'now-playing-head');
    const title = create(doc, 'strong', d.title ?? 'Unknown title', 'now-playing-title');
    const status = create(doc, 'span', d.playback_status,
      `capability-chip now-playing-status${d.playback_status === 'playing' ? ' positive' : ''}`);
    head.append(title, status);
    const meta = create(doc, 'div', undefined, 'now-playing-meta micro');
    meta.append(
      create(doc, 'span', d.artist ?? 'Unknown artist', 'now-playing-artist'),
      create(doc, 'span', d.album ?? 'Unknown album', 'now-playing-album'),
    );
    card.append(head, meta);
    const progress = formatProgress(d.elapsed_ms, d.duration_ms);
    if (progress.percent !== null) {
      const bar = doc.createElement('progress');
      bar.max = 100;
      bar.value = progress.percent;
      bar.setAttribute('aria-label', 'Playback progress');
      bar.setAttribute('aria-valuetext', progress.text);
      card.append(bar);
    }
    card.append(create(doc, 'span', progress.text, 'micro now-playing-time'));
    area.append(card);
  }
  function init(doc, transport = root.fetch, clocks = root) {
    const area = doc.getElementById('nowPlaying');
    const message = doc.getElementById('nowPlayingMessage');
    const card = doc.getElementById('nowPlayingCard');
    const clock = typeof clocks.now === 'function' ? () => clocks.now() : () => Date.now();
    const timerApi = {
      setTimeout: (fn, ms) => (typeof clocks.setTimeout === 'function' ? clocks.setTimeout(fn, ms) : setTimeout(fn, ms)),
      clearTimeout: (id) => (typeof clocks.clearTimeout === 'function' ? clocks.clearTimeout(id) : clearTimeout(id)),
    };
    let active = null;
    let stopped = false;
    let observed = 'Playback info live';
    const held = holder(clock, timerApi, MAX_AGE, (stale) => {
      flag(card, stale);
      message.textContent = stale ?? observed;
    });
    function clearSurface() {
      area.replaceChildren();
      flag(card, null);
    }
    function showUnavailable(error) {
      held.reset();
      forget(KEY);
      clearSurface();
      message.textContent = unavailable('Playback info', error);
    }
    function calmUnavailable(text) {
      held.reset();
      forget(KEY);
      clearSurface();
      message.textContent = text;
    }
    function failed(error, aborted) {
      if (stopped) return;
      if (error?.httpStatus === 403) {
        // A refusal evicts the card, retained page memory and any timer.
        showUnavailable(error);
        return;
      }
      if (error?.httpStatus === 503) {
        calmUnavailable('Playback info unavailable.');
        return;
      }
      if (error?.httpStatus === 404) {
        showUnavailable(error);
        return;
      }
      const text = aborted
        ? (doc.hidden === true ? 'Playback info paused while the tab is not visible.' : 'Playback info unavailable. Request timed out.')
        : unavailable('Playback info', error);
      if (!held.mark(text)) {
        clearSurface();
        message.textContent = text;
      }
    }
    async function refresh() {
      if (active || stopped) return;
      const controller = new AbortController();
      const request = { controller, timeout: null };
      active = request;
      const current = () => active === request;
      try {
        request.timeout = timerApi.setTimeout(() => {
          controller.abort();
          if (!current()) return;
          active = null;
          failed(Object.assign(new Error('Timed out'), { name: 'AbortError' }), true);
        }, TIMEOUT_MS);
        const response = await transport(URL, {
          method: 'GET', redirect: 'error', cache: 'no-store', credentials: 'same-origin', signal: controller.signal,
        });
        if (!current() || controller.signal.aborted || stopped) return;
        requireOk(response, KEY);
        const raw = await response.text();
        if (!current() || controller.signal.aborted || stopped) return;
        if (utf8Length(raw) > MAX_RESPONSE) throw new Error('Oversized response');
        const d = validate(raw);
        if (!d.available) {
          calmUnavailable('Nothing playing.');
          return;
        }
        const now = responseNow(response, clock);
        remember(KEY, raw, now, now, clock());
        render(d, doc);
        held.live(now, now);
      } catch (error) {
        if (!current()) return;
        failed(error, controller.signal.aborted);
      } finally {
        timerApi.clearTimeout(request.timeout);
        if (current()) active = null;
      }
    }
    doc.getElementById('reloadNowPlaying').addEventListener('click', () => { void refresh(); });
    if (typeof doc.addEventListener === 'function') doc.addEventListener('visibilitychange', () => {
      if (doc.hidden === true) {
        if (active) {
          const request = active;
          active = null;
          timerApi.clearTimeout(request.timeout);
          request.controller.abort();
        }
        if (!held.mark('Playback info paused while the tab is not visible.')) {
          clearSurface();
          message.textContent = 'Playback info paused while the tab is not visible.';
        }
        return;
      }
      if (root.CatPlayPrefs?.isPaused?.() !== true) void refresh();
    });
    void refresh();
    const timer = (typeof clocks.setInterval === 'function' ? clocks : root).setInterval(() => {
      if (doc.hidden !== true && root.CatPlayPrefs?.isPaused?.() !== true) void refresh();
    }, POLL_MS);
    return {
      refresh,
      stop() {
        stopped = true;
        held.reset();
        if (active) {
          timerApi.clearTimeout(active.timeout);
          active.controller.abort();
          active = null;
        }
        (typeof clocks.clearInterval === 'function' ? clocks : root).clearInterval(timer);
      },
    };
  }
  const api = { URL, validate, formatProgress, formatTime, render, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayNowPlaying = api;
  if (typeof document !== 'undefined' && document.getElementById('nowPlaying')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
