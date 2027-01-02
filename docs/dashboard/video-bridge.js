/* Opt-in, default-off WebUI H.264 video bridge (sink and source).
 *
 * Both sides are explicit-click only. Nothing here auto-connects or touches
 * storage, cookies, remote origins, or frame/stream logs.
 *
 * Firmware status: neither WebSocket producer is wired yet. The sink listens
 * on the same-origin /api/v1/video/mirror endpoint and the source sends to the
 * same-origin /api/v1/video/source endpoint, but current firmware returns no
 * stream/ingest on those paths. Until a firmware WebSocket producer exists the
 * UI reports a clean unavailable fallback instead of inventing video.
 *
 * Binary framing (one packet per WebSocket binary message):
 *   byte 0      flags: bit 0 = keyframe (0x01), other bits must be zero
 *   bytes 1..8  unsigned timestamp in microseconds, little-endian
 *   bytes 9..   Annex-B H.264 access unit payload (>= 1 byte)
 * A packet is at most 2 MiB including the 9-byte header.
 */
(function (root) {
  'use strict';

  const HEADER_BYTES = 9;
  const FLAG_KEYFRAME = 0x01;
  const MAX_PACKET_BYTES = 2 * 1024 * 1024;
  const MAX_PAYLOAD_BYTES = MAX_PACKET_BYTES - HEADER_BYTES;
  const DEFAULT_MAX_QUEUE = 3;
  const DEFAULT_MAX_ENCODE_QUEUE = 3;
  const DEFAULT_MAX_BUFFERED_BYTES = 512 * 1024;
  const DEFAULT_KEYFRAME_INTERVAL = 60;
  const H264_CODEC = 'avc1.42E01F';
  const MIRROR_ENDPOINT = '/api/v1/video/mirror';
  const SOURCE_ENDPOINT = '/api/v1/video/source';
  const WS_OPEN = 1;

  const MIN_WIDTH = 160;
  const MAX_WIDTH = 1280;
  const MIN_HEIGHT = 120;
  const MAX_HEIGHT = 720;
  const MIN_FPS = 1;
  const MAX_FPS = 60;
  const MIN_BITRATE_BPS = 64000;
  const MAX_BITRATE_BPS = 8000000;
  const H264_LEVEL_31_MAX_MBPS = 108000;
  const DEFAULT_SOURCE_CONFIG = Object.freeze({
    width: 1280,
    height: 720,
    fps: 30,
    bitrateBps: 2000000,
  });

  const FIRMWARE_PRODUCER_NOTE =
    'The firmware WebSocket video producer/ingest is not wired yet; this path is opt-in and default off.';

  function toBytes(value, label) {
    if (value instanceof Uint8Array) return value;
    if (typeof ArrayBuffer !== 'undefined' && value instanceof ArrayBuffer) {
      return new Uint8Array(value);
    }
    if (ArrayBuffer.isView(value)) {
      return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    }
    throw new TypeError(`${label} must be an ArrayBuffer or ArrayBufferView`);
  }

  function encodeFramePacket(isKeyframe, timestampUs, payload) {
    if (typeof isKeyframe !== 'boolean') {
      throw new TypeError('Invalid frame packet: isKeyframe must be a boolean');
    }
    let timestamp;
    if (typeof timestampUs === 'bigint') {
      if (timestampUs < 0n || timestampUs > BigInt(Number.MAX_SAFE_INTEGER)) {
        throw new RangeError('Invalid frame packet: timestamp out of range');
      }
      timestamp = Number(timestampUs);
    } else if (typeof timestampUs === 'number') {
      if (!Number.isSafeInteger(timestampUs) || timestampUs < 0) {
        throw new RangeError('Invalid frame packet: timestamp out of range');
      }
      timestamp = timestampUs;
    } else {
      throw new TypeError('Invalid frame packet: timestamp must be an integer');
    }
    const bytes = toBytes(payload, 'payload');
    if (bytes.byteLength === 0) {
      throw new RangeError('Invalid frame packet: truncated payload');
    }
    if (bytes.byteLength > MAX_PAYLOAD_BYTES) {
      throw new RangeError('Invalid frame packet: oversized');
    }
    const packet = new Uint8Array(HEADER_BYTES + bytes.byteLength);
    packet[0] = isKeyframe ? FLAG_KEYFRAME : 0;
    const view = new DataView(packet.buffer, packet.byteOffset, packet.byteLength);
    view.setBigUint64(1, BigInt(timestamp), true);
    packet.set(bytes, HEADER_BYTES);
    return packet;
  }

  function decodeFramePacket(buffer) {
    const bytes = toBytes(buffer, 'packet');
    if (bytes.byteLength > MAX_PACKET_BYTES) {
      throw new RangeError('Invalid frame packet: oversized');
    }
    if (bytes.byteLength < HEADER_BYTES + 1) {
      throw new RangeError('Invalid frame packet: truncated');
    }
    const flags = bytes[0];
    if ((flags & ~FLAG_KEYFRAME) !== 0) {
      throw new RangeError('Invalid frame packet: invalid flags');
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const rawTimestamp = view.getBigUint64(1, true);
    if (rawTimestamp > BigInt(Number.MAX_SAFE_INTEGER)) {
      throw new RangeError('Invalid frame packet: timestamp out of range');
    }
    return {
      isKeyframe: (flags & FLAG_KEYFRAME) !== 0,
      timestampUs: Number(rawTimestamp),
      payload: bytes.slice(HEADER_BYTES),
    };
  }

  function finiteNumber(value, fallback) {
    return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
  }

  function clampEven(value, fallback, min, max) {
    let n = Math.round(finiteNumber(value, fallback));
    if (n < min) n = min;
    if (n > max) n = max;
    if (n % 2 !== 0) n -= 1;
    if (n < min) n = min;
    if (n > max) n = max;
    return n;
  }

  function maxFpsForLevel31(width, height) {
    const macroblocksPerFrame = Math.ceil(width / 16) * Math.ceil(height / 16);
    if (macroblocksPerFrame <= 0) return MAX_FPS;
    const cap = Math.floor(H264_LEVEL_31_MAX_MBPS / macroblocksPerFrame);
    if (cap < MIN_FPS) return MIN_FPS;
    return Math.min(MAX_FPS, cap);
  }

  function clampSourceConfig(input) {
    const source = input && typeof input === 'object' ? input : {};
    const width = clampEven(source.width, DEFAULT_SOURCE_CONFIG.width, MIN_WIDTH, MAX_WIDTH);
    const height = clampEven(source.height, DEFAULT_SOURCE_CONFIG.height, MIN_HEIGHT, MAX_HEIGHT);
    let fps = Math.round(finiteNumber(source.fps, DEFAULT_SOURCE_CONFIG.fps));
    if (fps < MIN_FPS) fps = MIN_FPS;
    if (fps > MAX_FPS) fps = MAX_FPS;
    const level31Fps = maxFpsForLevel31(width, height);
    if (fps > level31Fps) fps = level31Fps;
    let bitrateBps = Math.round(finiteNumber(source.bitrateBps, DEFAULT_SOURCE_CONFIG.bitrateBps));
    if (bitrateBps < MIN_BITRATE_BPS) bitrateBps = MIN_BITRATE_BPS;
    if (bitrateBps > MAX_BITRATE_BPS) bitrateBps = MAX_BITRATE_BPS;
    return { width, height, fps, bitrateBps };
  }

  function normalizeMaxQueue(value) {
    if (typeof value !== 'number' || !Number.isFinite(value)) return DEFAULT_MAX_QUEUE;
    return Math.max(0, Math.min(64, Math.floor(value)));
  }

  function shouldDropForBackpressure(queueSize, isKeyframe, maxQueue = DEFAULT_MAX_QUEUE) {
    if (typeof isKeyframe !== 'boolean') {
      throw new TypeError('isKeyframe must be a boolean');
    }
    const queued = finiteNumber(queueSize, 0);
    const limit = normalizeMaxQueue(maxQueue);
    return !isKeyframe && Math.max(0, queued) > limit;
  }

  function normalizeLimit(value, fallback) {
    if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) return fallback;
    return Math.floor(value);
  }

  function normalizeKeyframeInterval(value) {
    if (typeof value !== 'number' || !Number.isFinite(value) || value < 1) {
      return DEFAULT_KEYFRAME_INTERVAL;
    }
    return Math.max(1, Math.min(600, Math.floor(value)));
  }

  function resolveSameOriginSocketUrl(endpoint, loc) {
    if (typeof endpoint !== 'string' || endpoint.length === 0 || endpoint.length > 512 ||
        /[\s\x00-\x1f]/.test(endpoint)) {
      throw new Error('Invalid video bridge endpoint');
    }
    const location = loc || root.location;
    if (!location || typeof location.href !== 'string') {
      if (/^\/(?!\/)/.test(endpoint)) return endpoint;
      throw new Error('Video bridge requires a same-origin http(s) location');
    }
    let base;
    let url;
    try {
      base = new URL(location.href);
      url = new URL(endpoint, location.href);
    } catch {
      throw new Error('Invalid video bridge endpoint');
    }
    if (base.protocol !== 'http:' && base.protocol !== 'https:') {
      throw new Error('Video bridge requires a same-origin http(s) location');
    }
    const expectedProtocol = base.protocol === 'https:' ? 'wss:' : 'ws:';
    const relativeEndpoint = !/^[a-z][a-z0-9+.-]*:/i.test(endpoint);
    if (relativeEndpoint) {
      if ((url.protocol !== 'http:' && url.protocol !== 'https:') || url.host !== base.host) {
        throw new Error('Video bridge endpoint must be same-origin');
      }
      url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
    } else if (url.protocol !== expectedProtocol || url.host !== base.host) {
      throw new Error('Video bridge endpoint must be same-origin');
    }
    if (url.username || url.password) {
      throw new Error('Video bridge endpoint must not contain credentials');
    }
    return url.href;
  }

  function optionOrGlobal(options, key, globalKey) {
    if (Object.hasOwn(options, key)) return options[key];
    return root[globalKey];
  }

  function normalizeEndpoint(options, fallback) {
    return typeof options.endpoint === 'string' ? options.endpoint : fallback;
  }

  function describeMirrorClose(event) {
    const code = event && event.code;
    const reason = String((event && event.reason) || '');
    if (code === 4403 || code === 1008 || /403|forbidden|disabled/i.test(reason)) {
      return 'Live preview is disabled or forbidden on this endpoint (403).';
    }
    if (code === 4503 || code === 1013 || /503|unavailable/i.test(reason)) {
      return 'Live preview endpoint is unavailable on this device (503).';
    }
    return 'Live preview unavailable: endpoint rejected the connection (403/503) or the firmware producer is not wired yet.';
  }

  function describeSourceClose(event) {
    const code = event && event.code;
    const reason = String((event && event.reason) || '');
    if (code === 4403 || code === 1008 || /403|forbidden|disabled/i.test(reason)) {
      return 'Screen share endpoint is disabled or forbidden (403).';
    }
    if (code === 4503 || code === 1013 || /503|unavailable/i.test(reason)) {
      return 'Screen share endpoint is unavailable (503; firmware ingest is not wired yet).';
    }
    return 'Screen share endpoint closed (403/503 or the firmware ingest is not wired yet).';
  }

  function createSink(options = {}) {
    const canvas = options.canvas || null;
    const status = options.status || null;
    const maxQueue = normalizeMaxQueue(options.maxQueue);
    const DecoderCtor = optionOrGlobal(options, 'DecoderImpl', 'VideoDecoder');
    const ChunkCtor = optionOrGlobal(options, 'ChunkImpl', 'EncodedVideoChunk');
    const WebSocketCtor = optionOrGlobal(options, 'WebSocketImpl', 'WebSocket');
    const codec = typeof options.codec === 'string' ? options.codec : H264_CODEC;

    let state = 'idle';
    let statusMessage = '';
    let decoder = null;
    let socket = null;
    let context = null;
    let awaitingKeyframe = true;
    let intentionalClose = false;
    let keepStatusOnClose = false;
    let generation = 0;
    let renderedFrames = 0;
    let decodedChunks = 0;
    let droppedChunks = 0;
    let invalidPackets = 0;

    function setStatus(nextState, message) {
      state = nextState;
      statusMessage = message;
      if (status && typeof status === 'object') status.textContent = message;
      if (typeof options.onStatus === 'function') {
        try { options.onStatus(nextState, message); } catch { /* Status UI must not break the bridge. */ }
      }
    }

    function initialSupportIssue() {
      if (typeof DecoderCtor !== 'function' || typeof ChunkCtor !== 'function') {
        return 'Live preview requires WebCodecs VideoDecoder, which this browser does not support.';
      }
      if (typeof WebSocketCtor !== 'function') {
        return 'Live preview requires WebSocket support.';
      }
      return null;
    }

    function closeDecoder() {
      const current = decoder;
      decoder = null;
      if (!current) return;
      try {
        if (current.state !== 'closed' && typeof current.close === 'function') current.close();
      } catch { /* Ignore decoder shutdown errors. */ }
    }

    function drawFrame(frame) {
      try {
        if (!frame) return;
        const width = Number(frame.displayWidth || frame.codedWidth || 0) || canvas.width;
        const height = Number(frame.displayHeight || frame.codedHeight || 0) || canvas.height;
        if (width > 0 && height > 0 && (canvas.width !== width || canvas.height !== height)) {
          canvas.width = width;
          canvas.height = height;
        }
        context.drawImage(frame, 0, 0, canvas.width, canvas.height);
        renderedFrames += 1;
      } catch {
        /* Rendering failures never skip the frame close below. */
      } finally {
        try { if (frame && typeof frame.close === 'function') frame.close(); } catch { /* Ignore close errors. */ }
      }
    }

    function feedPacket(packet) {
      if (!decoder) return 'dropped';
      if (awaitingKeyframe) {
        if (!packet.isKeyframe) {
          droppedChunks += 1;
          return 'dropped-awaiting-keyframe';
        }
        awaitingKeyframe = false;
      } else if (shouldDropForBackpressure(decoder.decodeQueueSize, packet.isKeyframe, maxQueue)) {
        awaitingKeyframe = true;
        droppedChunks += 1;
        return 'dropped-backpressure';
      }
      try {
        const chunk = new ChunkCtor({
          type: packet.isKeyframe ? 'key' : 'delta',
          timestamp: packet.timestampUs,
          data: packet.payload,
        });
        decoder.decode(chunk);
        decodedChunks += 1;
        return 'decoded';
      } catch {
        droppedChunks += 1;
        awaitingKeyframe = true;
        return 'decode-error';
      }
    }

    function handleControlMessage(data) {
      const text = String(data).slice(0, 256);
      keepStatusOnClose = true;
      try { if (socket && typeof socket.close === 'function') socket.close(1000, 'refused'); } catch { /* ignore */ }
      if (/403|forbidden|disabled/i.test(text)) {
        setStatus('unavailable', 'Live preview is disabled or forbidden on this endpoint (403).');
      } else if (/503|unavailable/i.test(text)) {
        setStatus('unavailable', 'Live preview endpoint is unavailable on this device (503).');
      } else {
        setStatus('unavailable', 'Live preview endpoint refused the stream.');
      }
    }

    function handleSocketMessage(data) {
      if (typeof data === 'string') {
        handleControlMessage(data);
        return;
      }
      let bytes;
      if (typeof ArrayBuffer !== 'undefined' && data instanceof ArrayBuffer) {
        bytes = new Uint8Array(data);
      } else if (ArrayBuffer.isView(data)) {
        bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
      } else if (typeof Blob !== 'undefined' && data instanceof Blob) {
        const generationAtReceive = generation;
        data.arrayBuffer().then((buffer) => {
          if (generation === generationAtReceive) handleSocketMessage(buffer);
        }, () => { invalidPackets += 1; });
        return;
      } else {
        invalidPackets += 1;
        return;
      }
      let packet;
      try {
        packet = decodeFramePacket(bytes);
      } catch {
        invalidPackets += 1;
        return;
      }
      feedPacket(packet);
    }

    function closeSocketWithoutStatus() {
      const current = socket;
      socket = null;
      if (!current) return;
      try {
        current.onopen = null;
        current.onmessage = null;
        current.onerror = null;
        current.onclose = null;
      } catch { /* ignore */ }
      try { if (typeof current.close === 'function') current.close(1000, 'stopped'); } catch { /* ignore */ }
    }

    function decoderFailed(token) {
      if (token !== generation) return;
      if (state !== 'live' && state !== 'connecting') return;
      keepStatusOnClose = true;
      closeSocketWithoutStatus();
      closeDecoder();
      setStatus('unavailable', 'Live preview decoder error. Reconnect to retry.');
    }

    function connect() {
      if (state === 'connecting' || state === 'live') return true;
      // Clean stale resources before validation so a refused session cannot
      // outlive a failed connect attempt or fire a late callback into it.
      const token = ++generation;
      intentionalClose = false;
      keepStatusOnClose = false;
      awaitingKeyframe = true;
      closeSocketWithoutStatus();
      closeDecoder();
      context = null;
      const issue = initialSupportIssue();
      if (issue) {
        setStatus('unsupported', issue);
        return false;
      }
      let url;
      try {
        url = resolveSameOriginSocketUrl(normalizeEndpoint(options, MIRROR_ENDPOINT), options.location);
      } catch {
        setStatus('unavailable', 'Live preview refuses this endpoint: it must be same-origin.');
        return false;
      }
      if (!canvas || typeof canvas.getContext !== 'function') {
        setStatus('unavailable', 'Live preview canvas is unavailable.');
        return false;
      }
      try {
        context = canvas.getContext('2d');
      } catch {
        context = null;
      }
      if (!context || typeof context.drawImage !== 'function') {
        setStatus('unavailable', 'Live preview canvas is unavailable.');
        return false;
      }
      let newDecoder = null;
      try {
        newDecoder = new DecoderCtor({
          output: (frame) => drawFrame(frame),
          error: () => decoderFailed(token),
        });
        newDecoder.configure({
          codec,
          optimizeForLatency: true,
          avc: { format: 'annexb' },
        });
      } catch {
        try { if (newDecoder && typeof newDecoder.close === 'function') newDecoder.close(); } catch { /* ignore */ }
        setStatus('unavailable', 'Live preview could not configure the H.264 decoder.');
        return false;
      }
      decoder = newDecoder;
      let ws;
      try {
        ws = new WebSocketCtor(url);
      } catch {
        closeDecoder();
        setStatus('unavailable', 'Live preview unavailable: could not open the connection.');
        return false;
      }
      socket = ws;
      try { ws.binaryType = 'arraybuffer'; } catch { /* ignore */ }
      setStatus('connecting', 'Connecting to live preview (firmware WebSocket producer is not wired yet).');
      ws.onopen = () => {
        if (socket !== ws || generation !== token) return;
        if (awaitingKeyframe) {
          setStatus('live', 'Live preview connected; waiting for an H.264 keyframe.');
        } else {
          setStatus('live', 'Live preview connected.');
        }
      };
      ws.onmessage = (event) => {
        if (socket !== ws || generation !== token) return;
        handleSocketMessage(event ? event.data : null);
      };
      ws.onerror = () => {
        if (socket !== ws || generation !== token) return;
        setStatus('unavailable', 'Live preview unavailable (403/503) or the firmware producer is not wired yet.');
      };
      ws.onclose = (event) => {
        if (socket !== ws || generation !== token) return;
        socket = null;
        closeDecoder();
        if (!intentionalClose && !keepStatusOnClose) {
          setStatus('unavailable', describeMirrorClose(event));
        }
      };
      return true;
    }

    function disconnect() {
      intentionalClose = true;
      generation += 1;
      awaitingKeyframe = true;
      closeSocketWithoutStatus();
      closeDecoder();
      setStatus('idle', 'Live preview stopped.');
    }

    const initialIssue = initialSupportIssue();
    if (initialIssue) {
      setStatus('unsupported', initialIssue);
    } else {
      setStatus('idle', 'Live preview is stopped. Start it explicitly to connect (firmware /api/v1/video/mirror WebSocket is not wired yet).');
    }

    return {
      connect,
      disconnect,
      handleSocketMessage,
      feedPacket,
      get state() { return state; },
      get statusMessage() { return statusMessage; },
      get stats() {
        return {
          renderedFrames,
          decodedChunks,
          droppedChunks,
          invalidPackets,
          awaitingKeyframe,
          decodeQueueSize: decoder ? (Number(decoder.decodeQueueSize) || 0) : 0,
        };
      },
      get decoder() { return decoder; },
      get socket() { return socket; },
      dispose() { disconnect(); },
    };
  }

  function initSink(doc, options = {}) {
    const elements = options.elements || {};
    const getElement = (id) => {
      if (!doc || typeof doc.getElementById !== 'function') return null;
      return doc.getElementById(id);
    };
    const startButton = elements.start || elements.button || getElement('videoMirrorStart');
    const stopButton = elements.stop || getElement('videoMirrorStop');
    const canvas = elements.canvas || options.canvas || getElement('videoMirrorCanvas');
    const status = elements.status || options.status || getElement('videoMirrorStatus');
    const sink = createSink({ ...options, canvas, status });
    const onStart = () => { sink.connect(); };
    const onStop = () => { sink.disconnect(); };
    if (startButton && typeof startButton.addEventListener === 'function') {
      startButton.addEventListener('click', onStart);
    }
    if (stopButton && typeof stopButton.addEventListener === 'function') {
      stopButton.addEventListener('click', onStop);
    }
    sink.elements = { start: startButton, stop: stopButton, canvas, status };
    sink.dispose = () => {
      if (startButton && typeof startButton.removeEventListener === 'function') {
        startButton.removeEventListener('click', onStart);
      }
      if (stopButton && typeof stopButton.removeEventListener === 'function') {
        stopButton.removeEventListener('click', onStop);
      }
      sink.disconnect();
    };
    return sink;
  }

  function createSource(options = {}) {
    const doc = options.doc || root.document || null;
    const status = options.status || null;
    const EncoderCtor = optionOrGlobal(options, 'EncoderImpl', 'VideoEncoder');
    const WebSocketCtor = optionOrGlobal(options, 'WebSocketImpl', 'WebSocket');
    const ProcessorCtor = optionOrGlobal(options, 'MediaStreamTrackProcessor', 'MediaStreamTrackProcessor');
    const VideoFrameCtor = optionOrGlobal(options, 'VideoFrameImpl', 'VideoFrame');
    const codec = typeof options.codec === 'string' ? options.codec : H264_CODEC;
    const maxBufferedBytes = normalizeLimit(options.maxBufferedBytes, DEFAULT_MAX_BUFFERED_BYTES);
    const maxEncodeQueue = normalizeMaxQueue(
      Object.hasOwn(options, 'maxEncodeQueue') ? options.maxEncodeQueue : DEFAULT_MAX_ENCODE_QUEUE
    );
    const keyframeInterval = normalizeKeyframeInterval(options.keyframeInterval);

    let state = 'idle';
    let statusMessage = '';
    let active = false;
    let starting = false;
    let stopInFlight = null;
    let encoder = null;
    let socket = null;
    let stream = null;
    let track = null;
    let stopFrames = null;
    let frameCount = 0;
    let pendingKeyframe = true;
    let awaitingKeyChunk = false;
    let generation = 0;
    let framesEncoded = 0;
    let framesDropped = 0;
    let chunksSent = 0;
    let chunksDropped = 0;

    function setStatus(nextState, message) {
      state = nextState;
      statusMessage = message;
      if (status && typeof status === 'object') status.textContent = message;
      if (typeof options.onStatus === 'function') {
        try { options.onStatus(nextState, message); } catch { /* Status UI must not break the bridge. */ }
      }
    }

    function resolveMediaDevices() {
      if (Object.hasOwn(options, 'mediaDevices')) return options.mediaDevices;
      const nav = root.navigator;
      return nav && nav.mediaDevices ? nav.mediaDevices : null;
    }

    function supportIssue() {
      if (typeof EncoderCtor !== 'function') {
        return 'Screen share requires WebCodecs VideoEncoder, which this browser does not support.';
      }
      if (typeof WebSocketCtor !== 'function') {
        return 'Screen share requires WebSocket support.';
      }
      const devices = resolveMediaDevices();
      if (!devices || typeof devices.getDisplayMedia !== 'function') {
        return 'Screen share is not supported in this browser (getDisplayMedia unavailable).';
      }
      return null;
    }

    function dropChunk() {
      chunksDropped += 1;
      pendingKeyframe = true;
      awaitingKeyChunk = true;
    }

    function sendChunk(chunk) {
      if (!chunk) return;
      // Deltas already queued in the encoder reference the dropped chunk.
      if (awaitingKeyChunk && chunk.type !== 'key') {
        chunksDropped += 1;
        return;
      }
      let packet;
      try {
        const payload = new Uint8Array(chunk.byteLength);
        chunk.copyTo(payload);
        packet = encodeFramePacket(chunk.type === 'key', chunk.timestamp, payload);
      } catch {
        dropChunk();
        return;
      }
      const ws = socket;
      if (!ws || ws.readyState !== WS_OPEN) {
        dropChunk();
        return;
      }
      const buffered = finiteNumber(Number(ws.bufferedAmount), 0);
      if (buffered > maxBufferedBytes) {
        dropChunk();
        return;
      }
      try {
        ws.send(packet);
        awaitingKeyChunk = false;
        chunksSent += 1;
      } catch {
        dropChunk();
      }
    }

    function onFrame(frame) {
      if (!active || !encoder) return;
      const ws = socket;
      if (!ws || ws.readyState !== WS_OPEN) {
        pendingKeyframe = true;
        return;
      }
      const encodeQueueSize = finiteNumber(Number(encoder.encodeQueueSize), 0);
      if (encodeQueueSize > maxEncodeQueue) {
        framesDropped += 1;
        pendingKeyframe = true;
        return;
      }
      const keyFrame = pendingKeyframe || (frameCount % keyframeInterval === 0);
      pendingKeyframe = false;
      frameCount += 1;
      try {
        encoder.encode(frame, { keyFrame });
        framesEncoded += 1;
      } catch {
        void stop('encoder-error', 'Screen share encoder failed.', 'unavailable');
      }
    }

    function startTrackProcessorPump(videoTrack) {
      const processor = new ProcessorCtor({ track: videoTrack });
      const reader = processor.readable.getReader();
      let cancelled = false;
      (async () => {
        try {
          for (;;) {
            const result = await reader.read();
            if (cancelled) {
              try { if (result && result.value && typeof result.value.close === 'function') result.value.close(); } catch { /* ignore */ }
              break;
            }
            if (!result || result.done) break;
            const frame = result.value;
            try {
              if (active) onFrame(frame);
            } finally {
              try { if (frame && typeof frame.close === 'function') frame.close(); } catch { /* ignore */ }
            }
          }
        } catch {
          if (active) void stop('frame-source-error', 'Screen share frame source failed.', 'unavailable');
        }
      })();
      return {
        stop() {
          cancelled = true;
          try {
            const pending = reader.cancel();
            if (pending && typeof pending.catch === 'function') pending.catch(() => {});
          } catch { /* ignore */ }
          try { if (typeof reader.releaseLock === 'function') reader.releaseLock(); } catch { /* ignore */ }
        },
      };
    }

    function startVideoElementPump(media, config) {
      const targetDoc = doc || root.document;
      if (!targetDoc || typeof targetDoc.createElement !== 'function' || typeof VideoFrameCtor !== 'function') {
        throw new Error('Screen share frame source unavailable');
      }
      const video = targetDoc.createElement('video');
      video.muted = true;
      video.playsInline = true;
      video.srcObject = media;
      let cancelled = false;
      let callbackHandle = null;
      let timer = null;
      const now = () => (typeof performance !== 'undefined' && typeof performance.now === 'function')
        ? performance.now() : Date.now();
      const capture = (timestampMs) => {
        if (cancelled || !active) return;
        try {
          const frame = new VideoFrameCtor(video, { timestamp: Math.round(timestampMs * 1000) });
          try { onFrame(frame); } finally {
            try { if (typeof frame.close === 'function') frame.close(); } catch { /* ignore */ }
          }
        } catch { /* Skip a frame the browser is not ready to expose. */ }
      };
      const schedule = () => {
        if (cancelled) return;
        if (typeof video.requestVideoFrameCallback === 'function') {
          callbackHandle = video.requestVideoFrameCallback((timestampMs) => {
            callbackHandle = null;
            capture(timestampMs);
            schedule();
          });
        } else {
          timer = setTimeout(() => {
            timer = null;
            capture(now());
            schedule();
          }, Math.max(1, Math.round(1000 / config.fps)));
        }
      };
      try {
        const playing = video.play && video.play();
        if (playing && typeof playing.catch === 'function') playing.catch(() => {});
      } catch { /* ignore */ }
      schedule();
      return {
        stop() {
          cancelled = true;
          if (timer !== null) {
            clearTimeout(timer);
            timer = null;
          }
          if (callbackHandle !== null && typeof video.cancelVideoFrameCallback === 'function') {
            try { video.cancelVideoFrameCallback(callbackHandle); } catch { /* ignore */ }
            callbackHandle = null;
          }
          try { if (typeof video.pause === 'function') video.pause(); } catch { /* ignore */ }
          try { video.srcObject = null; } catch { /* ignore */ }
        },
      };
    }

    function startFramePump(media, videoTrack, config) {
      if (typeof ProcessorCtor === 'function') return startTrackProcessorPump(videoTrack);
      return startVideoElementPump(media, config);
    }

    function stop(reason = 'stopped', message = null, finalState = 'idle') {
      // Coalesce repeated stops, but never skip a session started during a flush.
      if (stopInFlight && !active && !starting) return stopInFlight;
      const run = (async () => {
        const hadSession = active || starting || encoder !== null || socket !== null ||
          stream !== null || track !== null || stopFrames !== null;
        active = false;
        starting = false;
        generation += 1;
        const stopGeneration = generation;
        const localStop = stopFrames;
        stopFrames = null;
        const localTrack = track;
        track = null;
        const localStream = stream;
        stream = null;
        const localEncoder = encoder;
        encoder = null;
        const localSocket = socket;
        if (localStop) {
          try { localStop(); } catch { /* ignore */ }
        }
        const stopped = new Set();
        if (localTrack) {
          try { localTrack.onended = null; } catch { /* ignore */ }
          if (typeof localTrack.stop === 'function') {
            stopped.add(localTrack);
            try { localTrack.stop(); } catch { /* ignore */ }
          }
        }
        if (localStream && typeof localStream.getTracks === 'function') {
          for (const item of localStream.getTracks()) {
            if (item && !stopped.has(item) && typeof item.stop === 'function') {
              stopped.add(item);
              try { item.stop(); } catch { /* ignore */ }
            }
          }
        }
        if (localEncoder) {
          if (localEncoder.state !== 'closed' && typeof localEncoder.flush === 'function') {
            try { await localEncoder.flush(); } catch { /* ignore */ }
          }
          try {
            if (localEncoder.state !== 'closed' && typeof localEncoder.close === 'function') {
              localEncoder.close();
            }
          } catch { /* ignore */ }
        }
        if (localSocket) {
          try {
            localSocket.onopen = null;
            localSocket.onmessage = null;
            localSocket.onerror = null;
            localSocket.onclose = null;
          } catch { /* ignore */ }
          try {
            if (typeof localSocket.close === 'function') {
              localSocket.close(1000, reason === 'ended' ? 'ended' : 'stopped');
            }
          } catch { /* ignore */ }
          if (socket === localSocket) socket = null;
        }
        let text = message;
        if (!text) {
          if (reason === 'ended') text = 'Screen share ended.';
          else if (reason === 'hidden') text = 'Screen share stopped because the page was hidden.';
          else if (reason === 'socket-closed' || reason === 'socket-error') {
            text = 'Screen share stopped: source endpoint unavailable (firmware ingest is not wired yet).';
          } else if (reason === 'encoder-error' || reason === 'frame-source-error') {
            text = 'Screen share stopped after a capture or encoder error.';
          } else text = 'Screen share stopped.';
        }
        // A newer session owns the status if one started during the flush.
        if (generation === stopGeneration && (hadSession || message !== null)) setStatus(finalState, text);
        return true;
      })();
      stopInFlight = run;
      return run.finally(() => { if (stopInFlight === run) stopInFlight = null; });
    }

    function start() {
      if (active || starting) return Promise.resolve(false);
      const issue = supportIssue();
      if (issue) {
        setStatus('unsupported', issue);
        return Promise.resolve(false);
      }
      let endpointUrl;
      try {
        endpointUrl = resolveSameOriginSocketUrl(normalizeEndpoint(options, SOURCE_ENDPOINT), options.location);
      } catch {
        setStatus('unavailable', 'Screen share refuses this endpoint: it must be same-origin.');
        return Promise.resolve(false);
      }
      const rawConfig = typeof options.getConfig === 'function' ? options.getConfig() : options.config;
      const config = clampSourceConfig(rawConfig);
      const encodeConfig = {
        codec,
        width: config.width,
        height: config.height,
        bitrate: config.bitrateBps,
        framerate: config.fps,
        latencyMode: 'realtime',
        hardwareAcceleration: 'no-preference',
        avc: { format: 'annexb' },
      };
      const token = ++generation;
      starting = true;
      const run = (async () => {
        let localMedia = null;
        let localTrack = null;
        let localEncoder = null;
        let localSocket = null;
        let localStop = null;
        const cleanupLocal = async (flush) => {
          const pumpStop = localStop;
          localStop = null;
          if (pumpStop) {
            try { pumpStop(); } catch { /* ignore */ }
          }
          const stopped = new Set();
          if (localTrack) {
            try { localTrack.onended = null; } catch { /* ignore */ }
            if (typeof localTrack.stop === 'function') {
              stopped.add(localTrack);
              try { localTrack.stop(); } catch { /* ignore */ }
            }
          }
          if (localMedia && typeof localMedia.getTracks === 'function') {
            for (const item of localMedia.getTracks()) {
              if (item && !stopped.has(item) && typeof item.stop === 'function') {
                stopped.add(item);
                try { item.stop(); } catch { /* ignore */ }
              }
            }
          }
          if (localEncoder) {
            if (flush && localEncoder.state !== 'closed' && typeof localEncoder.flush === 'function') {
              try { await localEncoder.flush(); } catch { /* ignore */ }
            }
            try {
              if (localEncoder.state !== 'closed' && typeof localEncoder.close === 'function') {
                localEncoder.close();
              }
            } catch { /* ignore */ }
          }
          if (localSocket) {
            try {
              localSocket.onopen = null;
              localSocket.onmessage = null;
              localSocket.onerror = null;
              localSocket.onclose = null;
            } catch { /* ignore */ }
            try {
              if (typeof localSocket.close === 'function') localSocket.close(1000, 'stopped');
            } catch { /* ignore */ }
          }
          if (stream === localMedia) stream = null;
          if (track === localTrack) track = null;
          if (encoder === localEncoder) encoder = null;
          if (socket === localSocket) socket = null;
          if (stopFrames === pumpStop) stopFrames = null;
        };
        const fail = async (finalState, message) => {
          if (token !== generation) {
            await cleanupLocal(false);
            return false;
          }
          generation += 1;
          active = false;
          starting = false;
          await cleanupLocal(false);
          setStatus(finalState, message);
          return false;
        };
        try {
          setStatus('starting', 'Waiting for screen share selection...');
          const devices = resolveMediaDevices();
          const request = devices.getDisplayMedia({ video: true, audio: false });
          localMedia = await request;
          if (token !== generation) {
            await cleanupLocal(false);
            return false;
          }
          const videoTracks = localMedia && typeof localMedia.getVideoTracks === 'function'
            ? localMedia.getVideoTracks() : [];
          localTrack = videoTracks && videoTracks[0];
          if (!localTrack) {
            return fail('unavailable', 'Screen share did not provide a video track.');
          }
          stream = localMedia;
          track = localTrack;
          localTrack.onended = () => stop('ended');
          if (typeof EncoderCtor.isConfigSupported === 'function') {
            let support = null;
            try { support = await EncoderCtor.isConfigSupported(encodeConfig); } catch { support = null; }
            if (token !== generation) {
              await cleanupLocal(false);
              return false;
            }
            if (!support || support.supported !== true) {
              return fail('unsupported', 'H.264 screen sharing (avc1.42E01F) is not supported in this browser.');
            }
          }
          localEncoder = new EncoderCtor({
            output: (chunk) => { if (socket === localSocket) sendChunk(chunk); },
            error: () => { void stop('encoder-error', 'Screen share encoder failed.', 'unavailable'); },
          });
          encoder = localEncoder;
          localEncoder.configure(encodeConfig);
          localSocket = new WebSocketCtor(endpointUrl);
          socket = localSocket;
          try { localSocket.binaryType = 'arraybuffer'; } catch { /* ignore */ }
          localSocket.onopen = () => {
            if (socket !== localSocket || token !== generation) return;
            pendingKeyframe = true;
            setStatus('live', 'Sharing screen to the device (firmware ingest is not wired yet).');
          };
          localSocket.onmessage = () => { /* Source stream is send-only. */ };
          localSocket.onerror = () => {
            if (socket !== localSocket || token !== generation) return;
            setStatus('unavailable', 'Screen share endpoint unavailable (403/503) or the firmware ingest is not wired yet.');
          };
          localSocket.onclose = (event) => {
            if (socket !== localSocket || token !== generation) return;
            void stop('socket-closed', describeSourceClose(event), 'unavailable');
          };
          frameCount = 0;
          pendingKeyframe = true;
          awaitingKeyChunk = false;
          const pump = startFramePump(localMedia, localTrack, config);
          localStop = pump.stop;
          stopFrames = pump.stop;
          active = true;
          starting = false;
          if (localSocket.readyState === WS_OPEN) {
            setStatus('live', 'Sharing screen to the device (firmware ingest is not wired yet).');
          } else {
            setStatus('connecting', 'Connecting screen share source...');
          }
          return true;
        } catch (err) {
          if (token !== generation) {
            await cleanupLocal(false);
            return false;
          }
          const denied = err && (err.name === 'NotAllowedError' || err.name === 'AbortError') ||
            /cancel|denied|not allowed/i.test(String((err && err.message) || ''));
          return fail(
            denied ? 'idle' : 'unavailable',
            denied ? 'Screen share was cancelled.' : 'Screen share could not start. Check browser capture and WebCodecs support.'
          );
        }
      })();
      return run;
    }

    const initialIssue = supportIssue();
    if (initialIssue) setStatus('unsupported', initialIssue);
    else setStatus('idle', 'Screen share is stopped. Start it explicitly (firmware /api/v1/video/source WebSocket is not wired yet).');

    return {
      start,
      stop,
      requestKeyframe() { pendingKeyframe = true; },
      get state() { return state; },
      get statusMessage() { return statusMessage; },
      get stats() {
        return {
          framesEncoded,
          framesDropped,
          chunksSent,
          chunksDropped,
          pendingKeyframe,
          frameCount,
          maxBufferedBytes,
          maxEncodeQueue,
          keyframeInterval,
        };
      },
      get encoder() { return encoder; },
      get socket() { return socket; },
      get track() { return track; },
      dispose() { return stop('stopped'); },
    };
  }

  function initSource(doc, options = {}) {
    const elements = options.elements || {};
    const getElement = (id) => {
      if (!doc || typeof doc.getElementById !== 'function') return null;
      return doc.getElementById(id);
    };
    const startButton = elements.start || elements.button || getElement('videoSourceStart');
    const stopButton = elements.stop || getElement('videoSourceStop');
    const status = elements.status || options.status || getElement('videoSourceStatus');
    const source = createSource({ ...options, doc, status });
    const onStart = () => {
      const result = source.start();
      if (result && typeof result.catch === 'function') result.catch(() => {});
    };
    const onStop = () => { void source.stop(); };
    const onVisibility = () => {
      if (doc && doc.hidden === true) void source.stop('hidden');
    };
    if (startButton && typeof startButton.addEventListener === 'function') {
      startButton.addEventListener('click', onStart);
    }
    if (stopButton && typeof stopButton.addEventListener === 'function') {
      stopButton.addEventListener('click', onStop);
    }
    if (doc && typeof doc.addEventListener === 'function') {
      doc.addEventListener('visibilitychange', onVisibility);
    }
    source.elements = { start: startButton, stop: stopButton, status };
    source.dispose = () => {
      if (startButton && typeof startButton.removeEventListener === 'function') {
        startButton.removeEventListener('click', onStart);
      }
      if (stopButton && typeof stopButton.removeEventListener === 'function') {
        stopButton.removeEventListener('click', onStop);
      }
      if (doc && typeof doc.removeEventListener === 'function') {
        doc.removeEventListener('visibilitychange', onVisibility);
      }
      return source.stop('stopped');
    };
    return source;
  }

  function initVideoBridge(doc, options = {}) {
    if (!doc || typeof doc.getElementById !== 'function' || !doc.getElementById('videoBridge')) return null;
    const readNumber = (id, fallback) => {
      const el = doc.getElementById(id);
      if (!el || el.value === undefined || el.value === null || el.value === '') return fallback;
      return Number(el.value);
    };
    const readConfig = () => clampSourceConfig({
      width: readNumber('videoSourceWidth', DEFAULT_SOURCE_CONFIG.width),
      height: readNumber('videoSourceHeight', DEFAULT_SOURCE_CONFIG.height),
      fps: readNumber('videoSourceFps', DEFAULT_SOURCE_CONFIG.fps),
      bitrateBps: readNumber('videoSourceBitrate', DEFAULT_SOURCE_CONFIG.bitrateBps),
    });
    const sink = initSink(doc, options.sink || {});
    const source = initSource(doc, {
      ...(options.source || {}),
      doc,
      getConfig: readConfig,
    });
    const inputIds = [
      ['videoSourceWidth', 'width'],
      ['videoSourceHeight', 'height'],
      ['videoSourceFps', 'fps'],
      ['videoSourceBitrate', 'bitrateBps'],
    ];
    const inputListeners = [];
    const syncInputs = () => {
      const config = readConfig();
      for (const [id, key] of inputIds) {
        const el = doc.getElementById(id);
        if (el) {
          try { el.value = String(config[key]); } catch { /* ignore */ }
        }
      }
    };
    for (const [id] of inputIds) {
      const el = doc.getElementById(id);
      if (el && typeof el.addEventListener === 'function') {
        const listener = () => syncInputs();
        el.addEventListener('change', listener);
        inputListeners.push([el, listener]);
      }
    }
    return {
      sink,
      source,
      readConfig,
      dispose() {
        for (const [el, listener] of inputListeners) {
          if (typeof el.removeEventListener === 'function') el.removeEventListener('change', listener);
        }
        sink.dispose();
        return source.dispose();
      },
    };
  }

  const api = {
    HEADER_BYTES,
    FLAG_KEYFRAME,
    MAX_PACKET_BYTES,
    MAX_PAYLOAD_BYTES,
    DEFAULT_MAX_QUEUE,
    DEFAULT_MAX_ENCODE_QUEUE,
    DEFAULT_MAX_BUFFERED_BYTES,
    DEFAULT_KEYFRAME_INTERVAL,
    H264_CODEC,
    MIRROR_ENDPOINT,
    SOURCE_ENDPOINT,
    FIRMWARE_PRODUCER_NOTE,
    DEFAULT_SOURCE_CONFIG,
    MIN_WIDTH,
    MAX_WIDTH,
    MIN_HEIGHT,
    MAX_HEIGHT,
    MIN_FPS,
    MAX_FPS,
    MIN_BITRATE_BPS,
    MAX_BITRATE_BPS,
    H264_LEVEL_31_MAX_MBPS,
    encodeFramePacket,
    decodeFramePacket,
    clampSourceConfig,
    maxFpsForLevel31,
    shouldDropForBackpressure,
    resolveSameOriginSocketUrl,
    createSink,
    initSink,
    createSource,
    initSource,
    initVideoBridge,
  };

  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayVideoBridge = api;
  if (typeof document !== 'undefined' && document.getElementById('videoBridge')) initVideoBridge(document);
})(typeof globalThis !== 'undefined' ? globalThis : this);
