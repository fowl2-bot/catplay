/* Audio negotiation learning layer: what the head unit offered, what CatPlay
 * kept, and what the phone stream reports. Read-only GET; nothing is inferred.
 *
 * Wire contract (negotiation v2, issue #1116). Every key is required:
 *   { schema_version:1, sampled_at:RFC3339,
 *     realtime_codec:'none'|'aac_eld'|'opus', codec_profile:'auto'|'pcm_only'|'aac_eld',
 *     fallback_enabled:bool, fallback_applied:bool, buffer_ms_target:0..2000,
 *     active_stream: null | {stream_type, audio_type, negotiated_format:'label:mask',
 *                            duplex:bool, playing:bool, recorder_ready:bool},
 *     car_raw_formats:[{stream_type, audio_type, input:mask|null, output:mask|null}] (max 12),
 *     filtered_formats: same shape,
 *     issues:[{stream_type, audio_type, missing:'pcm'|'realtime_compressed'|'media_aac_lc'}] (max 16),
 *     recent_events:[{at:RFC3339, event}] (max 8, oldest first) }
 * A mask is an AudioFormat bit set as "0x" hex (128-bit). fallback_* refers to
 * PCM layout substitution, not to switching codecs. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember, forget } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL = '/api/v1/diagnostics/audio/negotiation';
  const MAX_AGE = 60000;
  const MAX_BYTES = 8192;
  const FIELDS = ['schema_version', 'sampled_at', 'realtime_codec', 'codec_profile', 'fallback_enabled',
    'fallback_applied', 'buffer_ms_target', 'active_stream', 'car_raw_formats', 'filtered_formats', 'issues', 'recent_events'];
  const STREAM_TYPES = ['invalid', 'general_audio', 'main_audio', 'alt_audio', 'main_high_audio', 'buffered_audio', 'screen', 'alt_screen'];
  const AUDIO_TYPES = ['any', 'default', 'alert', 'media', 'telephony', 'speech_recognition', 'compatibility'];
  const MISSING = ['pcm', 'realtime_compressed', 'media_aac_lc'];
  const CODECS = ['none', 'aac_eld', 'opus'];
  const PROFILES = ['auto', 'pcm_only', 'aac_eld'];
  const EVENTS = ['negotiated', 'stream_setup', 'playing', 'paused', 'stream_stopped'];
  const MASK = /^0x[0-9a-fA-F]{1,32}$/;
  const NEGOTIATED = /^[A-Za-z0-9\-/_]{1,32}:0x[0-9a-fA-F]{1,32}$/;

  /* Bit positions from AudioFormat in carplay/catplay_carplay/src/msg/streams.rs. */
  const FORMATS = (() => {
    const table = {};
    const add = (bit, codec, rate, channels, depth) => { table[bit] = [codec, rate, depth, channels].filter(Boolean).join(' '); };
    const ms = (bit, codec, rate, depth) => { add(bit, codec, rate, 'mono', depth); add(bit + 1, codec, rate, 'stereo', depth); };
    ['8k', '16k', '24k', '32k', '44.1k'].forEach((rate, i) => ms(2 + i * 2, 'PCM', rate));
    ms(12, 'PCM', '44.1k', '24-bit'); ms(14, 'PCM', '48k'); ms(16, 'PCM', '48k', '24-bit');
    const list = `18 ALAC 44.1k stereo|19 ALAC 44.1k stereo 24-bit|20 ALAC 48k stereo|21 ALAC 48k stereo 24-bit
22 AAC-LC 44.1k stereo|23 AAC-LC 48k stereo|24 AAC-ELD 44.1k stereo|25 AAC-ELD 48k stereo|26 AAC-ELD 16k mono
27 AAC-ELD 24k mono|28 Opus 16k mono|29 Opus 24k mono|30 Opus 48k mono|31 AAC-ELD 44.1k mono|32 AAC-ELD 48k mono
33 QC3 48k 5.1.2|34 QC3 48k 7.1.4|35 QC3 48k 9.1.6|38 PCM 48k 5.1.2|39 AAC-LC 5.1|40 AAC-LC 5.1.2|41 AAC-ELD 5.1
42 AAC-ELD 5.1.2|43 AAC-ELD 32k mono|44 PCM 5.1|45 PCM float mono|46 PCM float stereo|47 PCM float 5.1
48 PCM float 5.1.2|49 DD+ stereo|50 DD+ 5.1|51 DD+ 5.1.2|52 DD+ 7.1.4|53 DD+ 9.1.6|54 QAAC stereo|55 QAAC 5.1
56 QAAC 5.1.2|57 QAAC-HE stereo|58 QAAC-HE 5.1|60 QAAC-HE 5.1.2|61 QLAC 48k 24-bit stereo|62 QC3 stereo|63 QC3 5.1
64 APAC stereo|65 APAC 5.1|66 APAC 5.1.2|67 APAC 7.1|68 APAC 7.1.4|69 PCM float 7.1.4|70 QAAC 44.1k
71 QAAC-HE 44.1k|72 QAAC-HEv2 44.1k|73 QLAC 44.1k 24-bit|74 MP3 44.1k|75 MP3 48k|76 APAC 5.1.4|77 APAC 7.1.2
78 PCM 7.1|79 PCM float 7.1|80 PCM 5.1.4|81 PCM float 5.1.4|82 PCM 7.1.2|83 PCM float 7.1.2|84 PCM 7.1.4
85 ALAC 44.1k 20-bit|86 ALAC 48k 20-bit|87 AC-3 (QAC3) 5.1|88 E-AC-3 (QEC3) 7.1|89 PAAC 44.1k|90 AAC-LC 7.1
91 E-AC-3 5.1|92 APAC 9.1.6|93 PCM 9.1.6|94 PCM float 9.1.6`;
    for (const entry of list.split(/[|\n]/)) table[Number(entry.split(' ')[0])] = entry.slice(entry.indexOf(' ') + 1);
    return Object.freeze(table);
  })();
  /* null: unknown (not reported or malformed). []: measured empty set. */
  function decodeAudioFormatMask(hex) {
    if (typeof hex !== 'string' || !MASK.test(hex)) return null;
    let bits = BigInt(hex);
    const chips = [];
    for (let bit = 0; bits; bit++, bits >>= 1n) {
      if (bits & 1n) chips.push(Object.hasOwn(FORMATS, bit) ? FORMATS[bit] : `Unknown format (bit ${bit})`);
    }
    return chips;
  }

  const fail = () => { throw new Error('Invalid audio negotiation report'); };
  const exact = (o, keys) => {
    if (!o || typeof o !== 'object' || Array.isArray(o) || Object.keys(o).length !== keys.length ||
        keys.some((k) => !Object.hasOwn(o, k))) fail();
  };
  const nullable = (v, ok) => { if (v !== null && !ok(v)) fail(); };
  const bool = (v) => typeof v === 'boolean';
  const mask = (v) => typeof v === 'string' && MASK.test(v);
  const list = (v, max, item) => { if (!Array.isArray(v) || v.length > max) fail(); v.forEach(item); };
  const oneOf = (v, allowed) => { if (!allowed.includes(v)) fail(); };
  const roles = (o) => { if (!STREAM_TYPES.includes(o.stream_type) || !AUDIO_TYPES.includes(o.audio_type)) fail(); };
  function timestamp(v) {
    if (typeof v !== 'string' || v.length > 35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(v)) fail();
    const t = Date.parse(v);
    const [y, m, day] = v.slice(0, 10).split('-').map(Number);
    if (!Number.isFinite(t) || y < 1970 || y > 2200 || m < 1 || m > 12 || day < 1 ||
        day > new Date(Date.UTC(y, m, 0)).getUTCDate()) fail();
    return t;
  }
  const formatRow = (row) => {
    exact(row, ['stream_type', 'audio_type', 'input', 'output']);
    roles(row); nullable(row.input, mask); nullable(row.output, mask);
  };
  function validate(raw, now = Date.now(), maxAge = MAX_AGE) {
    if (typeof raw !== 'string' || new TextEncoder().encode(raw).length > MAX_BYTES) fail();
    let d;
    try { d = JSON.parse(raw); } catch { fail(); }
    exact(d, FIELDS);
    if (d.schema_version !== 1) fail();
    const t = timestamp(d.sampled_at);
    oneOf(d.realtime_codec, CODECS);
    oneOf(d.codec_profile, PROFILES);
    if (!bool(d.fallback_enabled) || !bool(d.fallback_applied)) fail();
    if (!Number.isSafeInteger(d.buffer_ms_target) || d.buffer_ms_target < 0 || d.buffer_ms_target > 2000) fail();
    if (d.active_stream !== null) {
      const s = d.active_stream;
      exact(s, ['stream_type', 'audio_type', 'negotiated_format', 'duplex', 'playing', 'recorder_ready']);
      roles(s);
      if (typeof s.negotiated_format !== 'string' || !NEGOTIATED.test(s.negotiated_format)) fail();
      for (const k of ['duplex', 'playing', 'recorder_ready']) if (!bool(s[k])) fail();
    }
    list(d.car_raw_formats, 12, formatRow);
    list(d.filtered_formats, 12, formatRow);
    list(d.issues, 16, (i) => { exact(i, ['stream_type', 'audio_type', 'missing']); roles(i); if (!MISSING.includes(i.missing)) fail(); });
    list(d.recent_events, 8, (e) => { exact(e, ['at', 'event']); timestamp(e.at); oneOf(e.event, EVENTS); });
    requireFresh(t, now, maxAge);
    return d;
  }

  const words = (v) => (v === null || v === undefined ? 'Unknown' : String(v).replaceAll('_', ' '));
  const yesNo = (v) => (v === null || v === undefined ? 'Unknown' : v ? 'Yes' : 'No');
  const codecName = (v) => (v === 'aac_eld' ? 'AAC-ELD' : v === 'opus' ? 'Opus' : v === 'none' ? 'None' : 'Unknown');
  const chipsText = (value) => {
    const chips = decodeAudioFormatMask(value);
    return chips === null ? 'Unknown' : chips.length ? chips.join(', ') : 'None';
  };
  /* negotiated_format is "label:mask"; the chips come from the mask. */
  const negotiatedText = (value) => chipsText(value?.slice(value.indexOf(':') + 1));
  function explainIssue(issue) {
    const role = `${words(issue.stream_type)} / ${words(issue.audio_type)}`;
    if (issue.missing === 'pcm') return `${role}: no usable PCM format. CatPlay offers the phone only 16-bit mono or stereo PCM that the car advertised, never 24-bit, float or surround. A two-way role needs the same layout for input and output.`;
    if (issue.missing === 'realtime_compressed') return `${role}: no compressed realtime format matches the car's PCM sample rate and channel count with the chosen codec.`;
    return `${role}: no AAC-LC format matches the car's media PCM shape.`;
  }
  function explainFallback(d) {
    if (!d.fallback_enabled) return 'PCM layout fallback is turned off on the device.';
    if (!d.fallback_applied) return 'No PCM layout fallback was applied.';
    return 'PCM layout fallback was applied: a role had no strict format match, so CatPlay offered it one PCM layout the car advertised for the same stream.';
  }
  /* Six hops. Only observed report and status-v1 fields annotate them. */
  function hops(d, status, statusStale = false) {
    const s = d?.active_stream ?? null;
    const link = (name) => words(status?.links?.[name] === 'unknown' ? null : status?.links?.[name]) +
      (statusStale && status ? ' (stale)' : '');
    return [
      ['iPhone RTP / AirPlay', `Stream: ${s ? `${words(s.stream_type)} / ${words(s.audio_type)}` : 'Unknown'}`],
      ['Wi-Fi / USB', `Phone session: ${link('phone_session')} · Wi-Fi: ${link('wifi')}`],
      ['catplay_carplay RX (decode + ring)', `Format: ${negotiatedText(s?.negotiated_format)} · Realtime codec: ${codecName(d?.realtime_codec)}`],
      ['PcmProxy (buffer_ms)', `Target: ${d && d.buffer_ms_target !== null ? `${d.buffer_ms_target} ms` : 'Unknown'} · Playing: ${yesNo(s?.playing)} · Recorder ready: ${yesNo(s?.recorder_ready)}`],
      ['catplay_c2a TX (USB NCM)', `Duplex: ${yesNo(s?.duplex)}`],
      ['Head unit', `Car USB link: ${link('car_usb')}`],
    ];
  }

  function init(doc, fetcher = root.fetch, clock = Date.now, timers = root) {
    const el = (id) => doc.getElementById(id);
    const message = el('audioNegotiationMessage');
    let report = null;
    let status = null;
    let pending = null;
    let statusStale = false;
    let observed = '';
    const create = (tag, text = '', className = '') => {
      const node = doc.createElement(tag);
      node.textContent = text;
      if (className) node.className = className;
      return node;
    };
    const card = (title, lines) => {
      const node = create('article', '', 'audio-card');
      node.append(create('strong', title), ...lines.map((line) => create('span', line)));
      return node;
    };
    const rows = (formats) => (formats.length
      ? formats.map((r) => card(`${words(r.stream_type)} / ${words(r.audio_type)}`,
        [`Out: ${chipsText(r.output)}`, `In: ${chipsText(r.input)}`]))
      : [create('p', 'No formats reported.', 'micro')]);
    function renderHops() {
      el('audioHops').replaceChildren(...hops(report, status, statusStale).map(([title, note]) => {
        const node = create('li', '', 'audio-card');
        node.append(create('strong', title), create('span', note));
        return node;
      }));
    }
    function renderReport() {
      renderHops();
      const d = report;
      if (!d) {
        for (const id of ['audioCarOffered', 'audioFiltered', 'audioActive']) el(id).replaceChildren(create('p', 'Unknown', 'micro'));
        for (const id of ['audioWhy', 'audioEvents']) el(id).replaceChildren();
        return;
      }
      el('audioCarOffered').replaceChildren(...rows(d.car_raw_formats));
      el('audioFiltered').replaceChildren(...rows(d.filtered_formats));
      const s = d.active_stream;
      el('audioActive').replaceChildren(s
        ? card(`${words(s.stream_type)} / ${words(s.audio_type)}`, [`Format: ${negotiatedText(s.negotiated_format)}`,
          `Playing: ${yesNo(s.playing)}`, `Duplex: ${yesNo(s.duplex)}`, `Recorder ready: ${yesNo(s.recorder_ready)}`])
        : create('p', 'No active stream reported.', 'micro'));
      el('audioWhy').replaceChildren(
        create('li', `Codec profile: ${words(d.codec_profile)} · Fallback enabled: ${yesNo(d.fallback_enabled)}`),
        create('li', explainFallback(d)),
        ...(d.issues.length ? d.issues.map((i) => create('li', explainIssue(i))) : [create('li', 'No negotiation issues reported.')]));
      el('audioEvents').replaceChildren(...d.recent_events.map((e) => create('li', `${e.at} · ${words(e.event)}`)));
    }
    const held = holder(clock, timers, MAX_AGE, (stale) => {
      for (const id of ['audioHops', 'audioCarOffered', 'audioFiltered', 'audioActive', 'audioWhy', 'audioEvents']) flag(el(id), stale);
      message.textContent = stale ?? observed;
    });
    function clear(text) {
      held.reset();
      report = null;
      renderReport();
      message.textContent = text;
    }
    // Keep the last report, marked stale, unless the device refuses access.
    function lost(text, error) {
      if (error?.httpStatus !== 403 && held.mark(text)) return;
      clear(text);
    }
    async function refresh() {
      if (pending || doc.hidden === true) return;
      const controller = new AbortController();
      const request = { controller, timeout: null };
      pending = request;
      request.timeout = timers.setTimeout(() => {
        controller.abort();
        if (pending === request) {
          pending = null;
          lost('Audio negotiation report unavailable. Request timed out. Refresh to retry.');
        }
      }, 4000);
      try {
        const reply = await fetcher(URL, { method: 'GET', redirect: 'error', cache: 'no-store', credentials: 'same-origin', signal: controller.signal });
        if (reply.status === 403) forget('audio_negotiation');
        if (pending !== request || controller.signal.aborted) return;
        requireOk(reply);
        if (reply.status !== 200) fail();
        const bounded = root.CatPlayDeepTools?.readBounded;
        if (!bounded) fail();
        const raw = await bounded(reply);
        if (pending !== request || controller.signal.aborted || doc.hidden === true) return;
        const now = responseNow(reply, clock);
        const d = validate(raw, now, Infinity);
        remember('audio_negotiation', raw, Date.parse(d.sampled_at), now, clock());
        report = d;
        renderReport();
        observed = `Audio negotiation observed at ${d.sampled_at}`;
        held.live(Date.parse(d.sampled_at), now);
      } catch (error) {
        if (pending === request) lost(unavailable('Audio negotiation report', error,
          'No current negotiation report. Refresh after a phone session starts.'), error);
      } finally {
        timers.clearTimeout(request.timeout);
        if (pending === request) pending = null;
      }
    }
    for (const id of ['reloadAudioNegotiation', 'reloadAudioDeep']) el(id).addEventListener('click', () => { void refresh(); });
    doc.addEventListener?.('visibilitychange', () => {
      if (doc.hidden === true) {
        if (pending) {
          timers.clearTimeout(pending.timeout);
          pending.controller.abort();
          pending = null;
        }
        lost('Audio negotiation report hidden while the tab is not visible.');
      } else lost('Audio negotiation report paused. Refresh for a current report.');
    });
    renderReport();
    void refresh();
    return { refresh, clear, status(snapshot, stale = false) { status = snapshot; statusStale = stale; renderHops(); } };
  }
  const api = { URL, FORMATS, decodeAudioFormatMask, validate, explainIssue, explainFallback, hops, init };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayAudioNegotiation = api;
  if (typeof document !== 'undefined' && document.getElementById('audioHops')) {
    root.CatPlayAudioNegotiationSession = init(document);
  }
})(typeof window === 'undefined' ? globalThis : window);
