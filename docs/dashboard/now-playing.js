/* Optional read-only Now Playing card. Polls the same-origin
 * GET /api/v1/media/now-playing summary and GET /api/v1/media/album-art,
 * validates both bounded responses and renders track text only through
 * textContent and artwork only through a Blob object URL in an <img>. No
 * storage, console logging, writes, raw error bodies or HTML sinks. A 403
 * evicts the card and retained page-memory observation, matching the other
 * dashboard panels. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, unavailable, holder, flag, remember, forget } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const NOW_PLAYING_URL = '/api/v1/media/now-playing';
  const ALBUM_ART_URL = '/api/v1/media/album-art';
  const KEY = 'now_playing';
  const MAX_RESPONSE = 2048;
  const MAX_TEXT = 256;
  const MAX_AGE = 15000;
  const POLL_MS = 5000;
  const TIMEOUT_MS = 4000;
  const MAX_ART_BYTES = 262144;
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
  function setHidden(img, hidden) {
    img.hidden = hidden;
    if (typeof img.setAttribute === 'function' && typeof img.removeAttribute === 'function') {
      if (hidden) img.setAttribute('hidden', '');
      else img.removeAttribute('hidden');
    }
  }
  function artImage(doc) {
    const img = create(doc, 'img', undefined, 'now-playing-art');
    img.alt = '';
    if (typeof img.setAttribute === 'function') img.setAttribute('alt', '');
    setHidden(img, true);
    return img;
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
    card.append(artImage(doc));
    area.append(card);
  }
  function findArtImage(node) {
    if (!node) return null;
    if (String(node.tagName).toLowerCase() === 'img' &&
        String(node.className || '').split(/\s+/).includes('now-playing-art')) return node;
    for (const child of node.children || []) {
      const found = findArtImage(child);
      if (found) return found;
    }
    return null;
  }
  function parseArtMime(headers) {
    let value;
    try { value = headers?.get?.('content-type'); } catch { value = null; }
    if (typeof value !== 'string') return null;
    const mime = value.split(';', 1)[0].trim().toLowerCase();
    return mime === 'image/jpeg' || mime === 'image/png' ? mime : null;
  }
  function validArtMagic(mime, bytes) {
    if (mime === 'image/jpeg') {
      return bytes.length >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff;
    }
    if (mime === 'image/png') {
      return bytes.length >= 8 && bytes[0] === 0x89 && bytes[1] === 0x50 &&
        bytes[2] === 0x4e && bytes[3] === 0x47 && bytes[4] === 0x0d &&
        bytes[5] === 0x0a && bytes[6] === 0x1a && bytes[7] === 0x0a;
    }
    return false;
  }
  function checkedBytes(buffer) {
    const bytes = buffer instanceof Uint8Array ? buffer
      : ArrayBuffer.isView(buffer)
        ? new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength)
        : new Uint8Array(buffer);
    if (bytes.byteLength === 0 || bytes.byteLength > MAX_ART_BYTES) {
      throw new Error('Invalid album art size');
    }
    return bytes;
  }
  function waitForImageLoad(url, signal) {
    if (typeof root.Image !== 'function') return Promise.resolve(true);
    return new Promise((resolve) => {
      const probe = new root.Image();
      let settled = false;
      const finish = (ok) => {
        if (settled) return;
        settled = true;
        probe.onload = null;
        probe.onerror = null;
        if (signal && typeof signal.removeEventListener === 'function') {
          signal.removeEventListener('abort', onAbort);
        }
        resolve(ok);
      };
      const onAbort = () => finish(false);
      if (signal) {
        if (signal.aborted) { finish(false); return; }
        if (typeof signal.addEventListener === 'function') {
          signal.addEventListener('abort', onAbort, { once: true });
        }
      }
      probe.onload = () => finish(true);
      probe.onerror = () => finish(false);
      probe.src = url;
    });
  }
  async function readArtBytes(response) {
    let declared;
    try { declared = response.headers?.get?.('content-length'); } catch { declared = null; }
    if (typeof declared === 'string' && /^\d+$/.test(declared.trim())) {
      const size = Number(declared.trim());
      if (!Number.isSafeInteger(size) || size === 0 || size > MAX_ART_BYTES) {
        throw new Error('Invalid album art size');
      }
    }
    if (response.body && typeof response.body.getReader === 'function') {
      const reader = response.body.getReader();
      const chunks = [];
      let total = 0;
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          if (!value || value.byteLength === 0) continue;
          const bytes = value instanceof Uint8Array ? value
            : ArrayBuffer.isView(value)
              ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
              : new Uint8Array(value);
          total += bytes.byteLength;
          if (total > MAX_ART_BYTES) throw new Error('Oversized album art');
          chunks.push(bytes);
        }
      } catch (error) {
        try { await reader.cancel(); } catch { /* ignore cancel failure */ }
        throw error;
      } finally {
        try { reader.releaseLock?.(); } catch { /* ignore lock failure */ }
      }
      if (total === 0 || total > MAX_ART_BYTES) throw new Error('Invalid album art size');
      const bytes = new Uint8Array(total);
      let offset = 0;
      for (const chunk of chunks) {
        bytes.set(chunk, offset);
        offset += chunk.byteLength;
      }
      return bytes;
    }
    if (typeof response.arrayBuffer === 'function') {
      return checkedBytes(await response.arrayBuffer());
    }
    if (typeof response.blob === 'function') {
      const blob = await response.blob();
      if (typeof blob?.size === 'number' && (blob.size === 0 || blob.size > MAX_ART_BYTES)) {
        throw new Error('Invalid album art size');
      }
      if (typeof blob?.arrayBuffer === 'function') return checkedBytes(await blob.arrayBuffer());
    }
    throw new Error('Invalid album art response');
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
    let artUrl = null;
    let artImageEl = null;
    const revokeArtUrl = (url) => {
      if (typeof url !== 'string' || url.length === 0) return;
      try {
        if (root.URL && typeof root.URL.revokeObjectURL === 'function') {
          root.URL.revokeObjectURL(url);
        }
      } catch { /* best effort teardown */ }
    };
    const clearArtImage = (img) => {
      if (!img) return;
      try { img.src = ''; } catch { /* ignore detached image */ }
      if (typeof img.removeAttribute === 'function') img.removeAttribute('src');
      setHidden(img, true);
    };
    function clearArtwork() {
      const previous = artUrl;
      const img = artImageEl;
      artUrl = null;
      artImageEl = null;
      if (img) clearArtImage(img);
      revokeArtUrl(previous);
    }
    function restoreArtwork(img) {
      if (!artUrl || !img) return;
      img.alt = '';
      if (typeof img.setAttribute === 'function') img.setAttribute('alt', '');
      img.src = artUrl;
      setHidden(img, false);
    }
    function abortArtworkFetch() {
      if (!active) return;
      timerApi.clearTimeout(active.artTimeout);
      active.artTimeout = null;
      if (!active.artController.signal.aborted) active.artController.abort();
    }
    function showArtwork(url, img) {
      const previous = artUrl;
      const oldImg = artImageEl;
      artUrl = url;
      artImageEl = img;
      if (oldImg && oldImg !== img) clearArtImage(oldImg);
      revokeArtUrl(previous);
      img.alt = '';
      if (typeof img.setAttribute === 'function') img.setAttribute('alt', '');
      img.src = url;
      setHidden(img, false);
    }
    const held = holder(clock, timerApi, MAX_AGE, (stale) => {
      flag(card, stale);
      message.textContent = stale ?? observed;
    });
    function clearSurface() {
      clearArtwork();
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
      clearArtwork();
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
    async function loadArtwork(request, current) {
      const controller = request.artController;
      const usable = () => !stopped && current() && !controller.signal.aborted;
      try {
        request.artTimeout = timerApi.setTimeout(() => controller.abort(), TIMEOUT_MS);
        const response = await transport(ALBUM_ART_URL, {
          method: 'GET', redirect: 'error', cache: 'no-store', credentials: 'same-origin', signal: controller.signal,
        });
        if (!usable()) return;
        if (response?.status !== 200) {
          clearArtwork();
          return;
        }
        const mime = parseArtMime(response.headers);
        if (!mime) {
          clearArtwork();
          return;
        }
        const bytes = await readArtBytes(response);
        if (!usable()) return;
        if (!validArtMagic(mime, bytes)) {
          clearArtwork();
          return;
        }
        const blob = new Blob([bytes], { type: mime });
        const url = root.URL.createObjectURL(blob);
        if (!usable()) {
          revokeArtUrl(url);
          return;
        }
        const loaded = await waitForImageLoad(url, controller.signal);
        if (!usable()) {
          revokeArtUrl(url);
          return;
        }
        if (!loaded) {
          revokeArtUrl(url);
          clearArtwork();
          return;
        }
        const img = artImageEl || findArtImage(area);
        if (!img) {
          revokeArtUrl(url);
          clearArtwork();
          return;
        }
        showArtwork(url, img);
      } catch {
        if (stopped) {
          clearArtwork();
          return;
        }
        if (!current()) return;
        clearArtwork();
      } finally {
        timerApi.clearTimeout(request.artTimeout);
      }
    }
    async function refresh() {
      if (active || stopped) return;
      const controller = new AbortController();
      const request = { controller, artController: new AbortController(), timeout: null, artTimeout: null };
      active = request;
      const current = () => active === request;
      try {
        request.timeout = timerApi.setTimeout(() => {
          controller.abort();
          request.artController.abort();
          if (!current()) return;
          active = null;
          failed(Object.assign(new Error('Timed out'), { name: 'AbortError' }), true);
        }, TIMEOUT_MS);
        const response = await transport(NOW_PLAYING_URL, {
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
        artImageEl = findArtImage(area);
        restoreArtwork(artImageEl);
        held.live(now, now);
        timerApi.clearTimeout(request.timeout);
        request.timeout = null;
        await loadArtwork(request, current);
      } catch (error) {
        if (!current()) return;
        failed(error, controller.signal.aborted);
      } finally {
        timerApi.clearTimeout(request.timeout);
        timerApi.clearTimeout(request.artTimeout);
        if (current()) active = null;
      }
    }
    const onPageHide = () => {
      abortArtworkFetch();
      clearArtwork();
    };
    const pagehideTarget = root && typeof root.addEventListener === 'function' ? root
      : (doc && typeof doc.addEventListener === 'function' ? doc : null);
    if (pagehideTarget) pagehideTarget.addEventListener('pagehide', onPageHide);
    doc.getElementById('reloadNowPlaying').addEventListener('click', () => { void refresh(); });
    if (typeof doc.addEventListener === 'function') doc.addEventListener('visibilitychange', () => {
      if (doc.hidden === true) {
        if (active) {
          const request = active;
          active = null;
          timerApi.clearTimeout(request.timeout);
          timerApi.clearTimeout(request.artTimeout);
          request.controller.abort();
          request.artController.abort();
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
        abortArtworkFetch();
        clearArtwork();
        if (active) {
          timerApi.clearTimeout(active.timeout);
          timerApi.clearTimeout(active.artTimeout);
          active.controller.abort();
          active.artController.abort();
          active = null;
        }
        (typeof clocks.clearInterval === 'function' ? clocks : root).clearInterval(timer);
        if (pagehideTarget && typeof pagehideTarget.removeEventListener === 'function') {
          pagehideTarget.removeEventListener('pagehide', onPageHide);
        }
      },
    };
  }
  const api = {
    URL: NOW_PLAYING_URL, ALBUM_ART_URL, MAX_ART_BYTES,
    validate, formatProgress, formatTime, render, init,
  };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayNowPlaying = api;
  if (typeof document !== 'undefined' && document.getElementById('nowPlaying')) init(document);
})(typeof window === 'undefined' ? globalThis : window);
