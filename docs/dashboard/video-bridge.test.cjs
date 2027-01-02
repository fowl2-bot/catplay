'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const bridge = require('./video-bridge.js');

const flush = async (turns = 3) => {
  for (let i = 0; i < turns; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
};

function makeNode(id) {
  return {
    id,
    textContent: '',
    width: 0,
    height: 0,
    children: [],
    attributes: {},
    listeners: new Map(),
    _ctx: null,
    append(...items) { this.children.push(...items); },
    appendChild(item) { this.children.push(item); return item; },
    replaceChildren() { this.children = []; },
    setAttribute(key, value) { this.attributes[key] = value; },
    addEventListener(type, fn) {
      if (!this.listeners.has(type)) this.listeners.set(type, new Set());
      this.listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) { this.listeners.get(type)?.delete(fn); },
    click() {
      for (const fn of [...(this.listeners.get('click') || [])]) fn({ type: 'click' });
    },
    getContext(type) {
      if (type === '2d' && !this._ctx) this._ctx = {};
      return this._ctx;
    },
  };
}

function makeDoc() {
  const nodes = new Map();
  const listeners = new Map();
  return {
    hidden: false,
    nodes,
    getElementById(id) {
      if (!nodes.has(id)) nodes.set(id, makeNode(id));
      return nodes.get(id);
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) { listeners.get(type)?.delete(fn); },
    dispatch(type) {
      for (const fn of [...(listeners.get(type) || [])]) fn({ type });
    },
    listenerCount(type) { return listeners.get(type)?.size || 0; },
  };
}

function makeSocketClass() {
  class FakeSocket {
    static instances = [];
    static OPEN = 1;
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      this.bufferedAmount = 0;
      this.sent = [];
      this.closed = null;
      this.binaryType = '';
      this.onopen = null;
      this.onmessage = null;
      this.onerror = null;
      this.onclose = null;
      FakeSocket.instances.push(this);
    }
    send(data) { this.sent.push(data); }
    close(code = 1000, reason = '') {
      this.closed = { code, reason };
      this.readyState = 3;
      const onclose = this.onclose;
      this.onclose = null;
      if (typeof onclose === 'function') onclose({ code, reason });
    }
    emitOpen() { this.readyState = 1; if (typeof this.onopen === 'function') this.onopen({}); }
    emitMessage(data) { if (typeof this.onmessage === 'function') this.onmessage({ data }); }
    emitClose(code = 1006, reason = '') {
      this.readyState = 3;
      if (typeof this.onclose === 'function') this.onclose({ code, reason });
    }
  }
  return FakeSocket;
}

function makeDecoderClass() {
  class FakeDecoder {
    static instances = [];
    constructor(init) {
      this.init = init;
      this.state = 'unconfigured';
      this.decodeQueueSize = 0;
      this.decoded = [];
      this.closed = 0;
      FakeDecoder.instances.push(this);
    }
    configure(config) { this.config = config; this.state = 'configured'; }
    decode(chunk) { this.decoded.push(chunk); }
    close() { this.closed += 1; this.state = 'closed'; }
    emitFrame(frame) { this.init.output(frame); }
  }
  return FakeDecoder;
}

class FakeEncodedVideoChunk {
  constructor(init) {
    this.type = init.type;
    this.timestamp = init.timestamp;
    this.data = init.data;
  }
}

function makeEncoderClass() {
  class FakeEncoder {
    static instances = [];
    static supported = true;
    static configs = [];
    static async isConfigSupported(config) {
      FakeEncoder.configs.push(config);
      return { supported: FakeEncoder.supported, config };
    }
    constructor(init) {
      this.init = init;
      this.state = 'unconfigured';
      this.config = null;
      this.encoded = [];
      this.encodeQueueSize = 0;
      this.flushed = 0;
      this.closed = 0;
      FakeEncoder.instances.push(this);
      FakeEncoder.last = this;
    }
    configure(config) { this.config = config; this.state = 'configured'; }
    encode(frame, options) { this.encoded.push({ frame, options }); }
    flush() { this.flushed += 1; return Promise.resolve(); }
    close() { this.closed += 1; this.state = 'closed'; }
    emit(chunk) { this.init.output(chunk); }
  }
  return FakeEncoder;
}

function makeReaderClass() {
  class FakeReader {
    constructor(frames = []) {
      this.frames = [...frames];
      this.pending = null;
      this.cancelled = false;
      this.released = false;
    }
    read() {
      if (this.frames.length > 0) return Promise.resolve({ done: false, value: this.frames.shift() });
      return new Promise((resolve) => { this.pending = resolve; });
    }
    cancel() {
      this.cancelled = true;
      if (this.pending) {
        const resolve = this.pending;
        this.pending = null;
        resolve({ done: true });
      }
      return Promise.resolve();
    }
    releaseLock() { this.released = true; }
    push(frame) {
      if (this.cancelled) {
        if (typeof frame.close === 'function') frame.close();
        return;
      }
      if (this.pending) {
        const resolve = this.pending;
        this.pending = null;
        resolve({ done: false, value: frame });
      } else {
        this.frames.push(frame);
      }
    }
  }
  return FakeReader;
}

function makeProcessorClass() {
  const Reader = makeReaderClass();
  class FakeProcessor {
    static instances = [];
    static initialFrames = [];
    constructor(options) {
      this.options = options;
      this.reader = new Reader(FakeProcessor.initialFrames.splice(0));
      this.readable = { getReader: () => this.reader };
      FakeProcessor.instances.push(this);
    }
  }
  return FakeProcessor;
}

function makeTrack() {
  return {
    kind: 'video',
    stopped: 0,
    onended: null,
    stop() { this.stopped += 1; },
  };
}

function makeStream(track) {
  const tracks = [track];
  return {
    tracks,
    getVideoTracks() { return tracks; },
    getTracks() { return tracks; },
  };
}

function makeSourceChunk(type, timestamp, bytes = Uint8Array.from([0, 0, 0, 1, 0x65])) {
  return {
    type,
    timestamp,
    byteLength: bytes.byteLength,
    copyTo(destination) { destination.set(bytes); },
  };
}

function makeSourceHarness(overrides = {}) {
  const doc = makeDoc();
  const track = makeTrack();
  const stream = makeStream(track);
  const mediaCalls = [];
  const mediaDevices = {
    getDisplayMedia: async (options) => {
      mediaCalls.push(options);
      return stream;
    },
  };
  const Encoder = makeEncoderClass();
  const Socket = makeSocketClass();
  const Processor = makeProcessorClass();
  const options = {
    doc,
    location: { href: 'https://catplay.local/admin', origin: 'https://catplay.local' },
    mediaDevices,
    EncoderImpl: Encoder,
    WebSocketImpl: Socket,
    MediaStreamTrackProcessor: Processor,
    ...overrides,
  };
  return { doc, track, stream, mediaCalls, mediaDevices, Encoder, Socket, Processor, options };
}

test('frame packet round-trips keyframe and delta packets with microsecond timestamps', () => {
  const keyPayload = Uint8Array.from([0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f]);
  const keyPacket = bridge.encodeFramePacket(true, 123456789, keyPayload);
  assert.equal(keyPacket.byteLength, bridge.HEADER_BYTES + keyPayload.byteLength);
  assert.equal(keyPacket[0], 0x01);
  const decodedKey = bridge.decodeFramePacket(keyPacket);
  assert.equal(decodedKey.isKeyframe, true);
  assert.equal(decodedKey.timestampUs, 123456789);
  assert.deepEqual([...decodedKey.payload], [...keyPayload]);

  const deltaPayload = Uint8Array.from([0, 0, 0, 1, 0x41, 0x9a]);
  const deltaPacket = bridge.encodeFramePacket(false, 9007199254740991, deltaPayload.buffer);
  assert.equal(deltaPacket[0], 0x00);
  const decodedDelta = bridge.decodeFramePacket(deltaPacket.buffer.slice(0));
  assert.equal(decodedDelta.isKeyframe, false);
  assert.equal(decodedDelta.timestampUs, 9007199254740991);
  assert.deepEqual([...decodedDelta.payload], [...deltaPayload]);

  assert.equal(bridge.decodeFramePacket(bridge.encodeFramePacket(true, 42n, deltaPayload)).timestampUs, 42);
  const payloadView = new DataView(Uint8Array.from([9, 0, 0, 0, 1, 0x65]).buffer, 1, 4);
  const fromView = bridge.decodeFramePacket(bridge.encodeFramePacket(false, 7, payloadView));
  assert.deepEqual([...fromView.payload], [0, 0, 0, 1]);
});

test('frame packet rejects truncated, invalid-flag, zero-payload and oversized inputs', () => {
  const valid = bridge.encodeFramePacket(true, 10, Uint8Array.from([0, 0, 0, 1, 0x65]));
  assert.throws(() => bridge.decodeFramePacket(new Uint8Array(0)), /truncated/i);
  assert.throws(() => bridge.decodeFramePacket(new Uint8Array(bridge.HEADER_BYTES)), /truncated/i);
  assert.throws(() => bridge.decodeFramePacket(valid.subarray(0, 4)), /truncated/i);
  const emptyPayload = new Uint8Array(bridge.HEADER_BYTES + 1);
  emptyPayload[0] = 1;
  const badFlag = valid.slice();
  badFlag[0] = 0x02;
  assert.throws(() => bridge.decodeFramePacket(badFlag), /flags/i);
  const badFlagHigh = valid.slice();
  badFlagHigh[0] = 0x81;
  assert.throws(() => bridge.decodeFramePacket(badFlagHigh), /flags/i);
  const oversized = new Uint8Array(bridge.MAX_PACKET_BYTES + 1);
  oversized[0] = 0x01;
  assert.throws(() => bridge.decodeFramePacket(oversized), /oversized/i);
  const hugeTimestamp = valid.slice();
  new DataView(hugeTimestamp.buffer).setBigUint64(1, BigInt(Number.MAX_SAFE_INTEGER) + 1n, true);
  assert.throws(() => bridge.decodeFramePacket(hugeTimestamp), /timestamp/i);
  assert.throws(() => bridge.encodeFramePacket(true, 1, new Uint8Array(0)), /truncated/i);
  assert.throws(
    () => bridge.encodeFramePacket(true, 1, new Uint8Array(bridge.MAX_PAYLOAD_BYTES + 1)),
    /oversized/i
  );
  assert.throws(() => bridge.encodeFramePacket(1, 1, valid), /boolean/i);
  assert.throws(() => bridge.encodeFramePacket(true, -1, valid), /timestamp/i);
  assert.throws(() => bridge.encodeFramePacket(true, 1.5, valid), /timestamp/i);
  assert.throws(() => bridge.decodeFramePacket('not-bytes'), /ArrayBuffer/i);
});

test('clampSourceConfig enforces even dimensions and safe bounds', () => {
  assert.deepEqual(bridge.clampSourceConfig({}), {
    width: 1280, height: 720, fps: 30, bitrateBps: 2000000,
  });
  assert.deepEqual(bridge.clampSourceConfig({ width: 801, height: 451, fps: 120, bitrateBps: 99999999 }), {
    width: 800, height: 450, fps: 60, bitrateBps: 8000000,
  });
  assert.deepEqual(bridge.clampSourceConfig({ width: 1, height: 1, fps: 0, bitrateBps: 1 }), {
    width: bridge.MIN_WIDTH, height: bridge.MIN_HEIGHT, fps: 1, bitrateBps: bridge.MIN_BITRATE_BPS,
  });
  assert.deepEqual(bridge.clampSourceConfig({ width: 9999, height: 9999, fps: 999, bitrateBps: -5 }), {
    width: bridge.MAX_WIDTH, height: bridge.MAX_HEIGHT, fps: 30, bitrateBps: bridge.MIN_BITRATE_BPS,
  });
  assert.equal(bridge.maxFpsForLevel31(1280, 720), 30);
  assert.equal(bridge.clampSourceConfig({ width: 1280, height: 720, fps: 60 }).fps, 30);
  assert.equal(bridge.clampSourceConfig({ width: 1280, height: 720, fps: 31 }).fps, 30);
  assert.equal(bridge.clampSourceConfig({ width: 640, height: 360, fps: 60 }).fps, 60);
  assert.deepEqual(bridge.clampSourceConfig({ width: 159, height: 121, fps: NaN, bitrateBps: Infinity }), {
    width: 160, height: 120, fps: 30, bitrateBps: 2000000,
  });
  assert.equal(bridge.clampSourceConfig({ width: 161, height: 481 }).width % 2, 0);
  assert.equal(bridge.clampSourceConfig({ width: 161, height: 481 }).height % 2, 0);
});

test('shouldDropForBackpressure drops non-keyframes over the queue limit and always allows keyframes', () => {
  assert.equal(bridge.shouldDropForBackpressure(3, false, 3), false);
  assert.equal(bridge.shouldDropForBackpressure(4, false, 3), true);
  assert.equal(bridge.shouldDropForBackpressure(4, false), true);
  assert.equal(bridge.shouldDropForBackpressure(100, true, 3), false);
  assert.equal(bridge.shouldDropForBackpressure(1, false, 0), true);
  assert.equal(bridge.shouldDropForBackpressure(0, true, 0), false);
  assert.throws(() => bridge.shouldDropForBackpressure(4, 1, 3), /boolean/i);
});

test('sink never auto-connects, only uses same-origin endpoints, and closes every VideoFrame', () => {
  const doc = makeDoc();
  const canvas = doc.getElementById('videoMirrorCanvas');
  const frames = [];
  let throwOnDraw = false;
  canvas.getContext = () => ({
    drawImage(frame) {
      if (throwOnDraw) throw new Error('draw failed');
      frames.push(frame);
    },
  });
  const Encoder = makeDecoderClass();
  const Socket = makeSocketClass();
  const sink = bridge.initSink(doc, {
    location: { href: 'https://catplay.local/admin', origin: 'https://catplay.local' },
    WebSocketImpl: Socket,
    DecoderImpl: Encoder,
    ChunkImpl: FakeEncodedVideoChunk,
  });
  assert.equal(Socket.instances.length, 0);
  assert.equal(Encoder.instances.length, 0);
  assert.equal(sink.state, 'idle');

  doc.getElementById('videoMirrorStart').click();
  assert.equal(Socket.instances.length, 1);
  const socket = Socket.instances[0];
  assert.equal(socket.url, 'wss://catplay.local/api/v1/video/mirror');
  assert.equal(socket.binaryType, 'arraybuffer');
  assert.equal(Encoder.instances.length, 1);
  const decoder = Encoder.instances[0];
  assert.equal(decoder.config.codec, 'avc1.42E01F');
  assert.deepEqual(decoder.config.avc, { format: 'annexb' });
  assert.equal(decoder.config.optimizeForLatency, true);
  assert.equal(sink.state, 'connecting');

  socket.emitOpen();
  assert.equal(sink.state, 'live');

  const delta = bridge.encodeFramePacket(false, 100, Uint8Array.from([0, 0, 0, 1, 0x41]));
  socket.emitMessage(delta);
  assert.equal(decoder.decoded.length, 0, 'delta before an IDR is ignored');
  assert.equal(sink.stats.droppedChunks, 1);

  const key = bridge.encodeFramePacket(true, 200, Uint8Array.from([0, 0, 0, 1, 0x67, 0x42]));
  socket.emitMessage(key.buffer.slice(key.byteOffset, key.byteOffset + key.byteLength));
  assert.equal(decoder.decoded.length, 1);
  assert.equal(decoder.decoded[0].type, 'key');
  assert.equal(decoder.decoded[0].timestamp, 200);
  assert.deepEqual([...decoder.decoded[0].data], [0, 0, 0, 1, 0x67, 0x42]);

  const frame1 = { displayWidth: 640, displayHeight: 360, closed: 0, close() { this.closed += 1; } };
  decoder.emitFrame(frame1);
  assert.equal(frame1.closed, 1);
  assert.equal(canvas.width, 640);
  assert.equal(canvas.height, 360);
  assert.equal(frames.length, 1);

  throwOnDraw = true;
  const frame2 = { codedWidth: 320, codedHeight: 180, closed: 0, close() { this.closed += 1; } };
  decoder.emitFrame(frame2);
  assert.equal(frame2.closed, 1, 'frame closes even when drawing throws');

  socket.emitMessage(new Uint8Array([1, 2, 3]));
  assert.equal(sink.stats.invalidPackets, 1);
  assert.equal(decoder.decoded.length, 1);

  sink.disconnect();
  assert.equal(decoder.closed, 1);
  assert.equal(socket.closed.code, 1000);
  assert.equal(sink.state, 'idle');
});

test('sink refuses non-same-origin endpoints and reports WebCodecs fallback cleanly', () => {
  for (const endpoint of [
    'wss://evil.example/api/v1/video/mirror',
    '//evil.example/api/v1/video/mirror',
    'http://catplay.local/api/v1/video/mirror',
  ]) {
    const doc = makeDoc();
    const Socket = makeSocketClass();
    const Decoder = makeDecoderClass();
    const sink = bridge.initSink(doc, {
      endpoint,
      location: { href: 'https://catplay.local/admin', origin: 'https://catplay.local' },
      WebSocketImpl: Socket,
      DecoderImpl: Decoder,
      ChunkImpl: FakeEncodedVideoChunk,
    });
    doc.getElementById('videoMirrorStart').click();
    assert.equal(Socket.instances.length, 0, `refused ${endpoint}`);
    assert.equal(Decoder.instances.length, 0);
    assert.equal(sink.state, 'unavailable');
    assert.match(sink.statusMessage, /same-origin/i);
  }

  const doc = makeDoc();
  const Socket = makeSocketClass();
  const sink = bridge.createSink({
    canvas: doc.getElementById('videoMirrorCanvas'),
    status: doc.getElementById('videoMirrorStatus'),
    location: { href: 'https://catplay.local/admin' },
    WebSocketImpl: Socket,
    DecoderImpl: null,
    ChunkImpl: null,
  });
  assert.equal(sink.state, 'unsupported');
  assert.match(sink.statusMessage, /VideoDecoder/i);
  assert.equal(sink.connect(), false);
  assert.equal(Socket.instances.length, 0);
});

test('sink backpressure drops deltas, waits for IDR, and reports 403/503 close fallbacks', () => {
  const doc = makeDoc();
  const canvas = doc.getElementById('videoMirrorCanvas');
  canvas.getContext = () => ({ drawImage() {} });
  const Decoder = makeDecoderClass();
  const Socket = makeSocketClass();
  const sink = bridge.initSink(doc, {
    canvas,
    location: { href: 'https://catplay.local/admin' },
    WebSocketImpl: Socket,
    DecoderImpl: Decoder,
    ChunkImpl: FakeEncodedVideoChunk,
  });
  doc.getElementById('videoMirrorStart').click();
  const socket = Socket.instances[0];
  const decoder = Decoder.instances[0];
  socket.emitOpen();

  const key = bridge.encodeFramePacket(true, 10, Uint8Array.from([0, 0, 0, 1, 0x65]));
  const delta = bridge.encodeFramePacket(false, 11, Uint8Array.from([0, 0, 0, 1, 0x41]));
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(key)), 'decoded');
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(delta)), 'decoded');

  decoder.decodeQueueSize = 4;
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(delta)), 'dropped-backpressure');
  assert.equal(decoder.decoded.length, 2);
  decoder.decodeQueueSize = 0;
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(delta)), 'dropped-awaiting-keyframe');
  assert.equal(decoder.decoded.length, 2);
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(key)), 'decoded');
  assert.equal(decoder.decoded.length, 3);
  assert.equal(decoder.decoded[2].type, 'key');
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(delta)), 'decoded');
  assert.equal(decoder.decoded.length, 4);

  decoder.decodeQueueSize = 99;
  assert.equal(sink.feedPacket(bridge.decodeFramePacket(key)), 'decoded');
  assert.equal(sink.stats.droppedChunks, 2);

  sink.disconnect();
  doc.getElementById('videoMirrorStart').click();
  const denied = Socket.instances[1];
  const deniedDecoder = Decoder.instances[1];
  denied.emitClose(4403, 'forbidden');
  assert.equal(sink.state, 'unavailable');
  assert.match(sink.statusMessage, /403/);
  assert.equal(deniedDecoder.closed, 1);

  doc.getElementById('videoMirrorStart').click();
  const busy = Socket.instances[2];
  busy.emitClose(4503, 'service unavailable');
  assert.equal(sink.state, 'unavailable');
  assert.match(sink.statusMessage, /503/);
});

test('source stays off until click, uses safe config, and stops tracks, encoder and socket cleanly', async () => {
  const h = makeSourceHarness({
    config: { width: 801, height: 451, fps: 120, bitrateBps: 99999999 },
  });
  const source = bridge.initSource(h.doc, h.options);
  assert.equal(source.state, 'idle');
  assert.equal(h.mediaCalls.length, 0);
  assert.equal(h.Encoder.instances.length, 0);
  assert.equal(h.Socket.instances.length, 0);
  assert.equal(h.Processor.instances.length, 0);
  assert.equal(h.doc.listenerCount('visibilitychange'), 1);

  h.doc.getElementById('videoSourceStart').click();
  await flush();
  assert.equal(h.mediaCalls.length, 1);
  assert.deepEqual(h.mediaCalls[0], { video: true, audio: false });
  assert.equal(h.Encoder.instances.length, 1);
  const encoder = h.Encoder.instances[0];
  assert.equal(encoder.config.codec, 'avc1.42E01F');
  assert.deepEqual(encoder.config.avc, { format: 'annexb' });
  assert.equal(encoder.config.width, 800);
  assert.equal(encoder.config.height, 450);
  assert.equal(encoder.config.framerate, 60);
  assert.equal(encoder.config.bitrate, 8000000);
  assert.equal(encoder.config.latencyMode, 'realtime');
  assert.equal(h.Socket.instances.length, 1);
  const socket = h.Socket.instances[0];
  assert.equal(socket.url, 'wss://catplay.local/api/v1/video/source');
  assert.equal(socket.binaryType, 'arraybuffer');
  assert.equal(typeof h.track.onended, 'function');
  assert.equal(h.Processor.instances.length, 1);
  assert.equal(h.Processor.instances[0].options.track, h.track);
  assert.equal(source.state, 'connecting');

  socket.emitOpen();
  assert.equal(source.state, 'live');

  h.doc.getElementById('videoSourceStop').click();
  await flush();
  assert.equal(h.track.stopped, 1);
  assert.equal(encoder.flushed, 1);
  assert.equal(encoder.closed, 1);
  assert.equal(socket.closed.code, 1000);
  assert.equal(socket.onclose, null);
  assert.equal(h.Processor.instances[0].reader.cancelled, true);
  assert.equal(h.track.onended, null);
  assert.equal(source.state, 'idle');
  assert.match(source.statusMessage, /stopped/i);
});

test('source stops on track.onended and on page visibility hidden', async () => {
  const endedHarness = makeSourceHarness();
  const endedSource = bridge.initSource(endedHarness.doc, endedHarness.options);
  endedHarness.doc.getElementById('videoSourceStart').click();
  await flush();
  endedHarness.Socket.instances[0].emitOpen();
  await endedHarness.track.onended();
  await flush();
  assert.equal(endedHarness.track.stopped, 1);
  assert.equal(endedHarness.Encoder.instances[0].flushed, 1);
  assert.equal(endedHarness.Encoder.instances[0].closed, 1);
  assert.equal(endedHarness.Socket.instances[0].closed.code, 1000);
  assert.equal(endedSource.state, 'idle');
  assert.match(endedSource.statusMessage, /ended/i);

  const hiddenHarness = makeSourceHarness();
  const hiddenSource = bridge.initSource(hiddenHarness.doc, hiddenHarness.options);
  hiddenHarness.doc.getElementById('videoSourceStart').click();
  await flush();
  hiddenHarness.Socket.instances[0].emitOpen();
  hiddenHarness.doc.hidden = false;
  hiddenHarness.doc.dispatch('visibilitychange');
  await flush();
  assert.equal(hiddenHarness.track.stopped, 0);
  assert.equal(hiddenHarness.Socket.instances[0].closed, null);
  hiddenHarness.doc.hidden = true;
  hiddenHarness.doc.dispatch('visibilitychange');
  await flush();
  assert.equal(hiddenHarness.track.stopped, 1);
  assert.equal(hiddenHarness.Encoder.instances[0].flushed, 1);
  assert.equal(hiddenHarness.Encoder.instances[0].closed, 1);
  assert.equal(hiddenHarness.Socket.instances[0].closed.code, 1000);
  assert.equal(hiddenSource.state, 'idle');
  assert.match(hiddenSource.statusMessage, /hidden/i);
});

test('source drops chunks over bufferedAmount pressure and recovers with a keyframe', async () => {
  const h = makeSourceHarness({ maxBufferedBytes: 128 * 1024 });
  const source = bridge.initSource(h.doc, h.options);
  h.doc.getElementById('videoSourceStart').click();
  await flush();
  const socket = h.Socket.instances[0];
  const encoder = h.Encoder.instances[0];
  socket.emitOpen();

  socket.bufferedAmount = 128 * 1024 + 1;
  encoder.emit(makeSourceChunk('delta', 1000));
  assert.equal(socket.sent.length, 0);
  assert.equal(source.stats.chunksDropped, 1);
  assert.equal(source.stats.pendingKeyframe, true);

  socket.bufferedAmount = 128 * 1024;
  encoder.emit(makeSourceChunk('key', 2000, Uint8Array.from([0, 0, 0, 1, 0x67, 0x42])));
  assert.equal(socket.sent.length, 1);
  assert.equal(source.stats.chunksSent, 1);
  const decoded = bridge.decodeFramePacket(socket.sent[0]);
  assert.equal(decoded.isKeyframe, true);
  assert.equal(decoded.timestampUs, 2000);
  assert.deepEqual([...decoded.payload], [0, 0, 0, 1, 0x67, 0x42]);

  socket.bufferedAmount = 128 * 1024;
  encoder.emit(makeSourceChunk('key', 3000));
  assert.equal(socket.sent.length, 2, 'boundary at configured cap still sends');

  await source.stop();
  assert.equal(h.track.stopped, 1);
});

test('source encodes periodic keyframes every 60 frames and on demand', async () => {
  const h = makeSourceHarness({ keyframeInterval: 60 });
  const source = bridge.initSource(h.doc, h.options);
  h.doc.getElementById('videoSourceStart').click();
  await flush();
  h.Socket.instances[0].emitOpen();
  const encoder = h.Encoder.instances[0];
  const reader = h.Processor.instances[0].reader;
  const frames = [];
  for (let i = 0; i < 61; i += 1) {
    const frame = { closed: 0, close() { this.closed += 1; } };
    frames.push(frame);
    reader.push(frame);
    await flush(1);
  }
  assert.equal(encoder.encoded.length, 61);
  assert.deepEqual(
    encoder.encoded.map((entry) => entry.options.keyFrame),
    Array.from({ length: 61 }, (_, index) => index === 0 || index === 60)
  );
  assert.equal(frames.every((frame) => frame.closed === 1), true);

  source.requestKeyframe();
  const onDemand = { closed: 0, close() { this.closed += 1; } };
  reader.push(onDemand);
  await flush(1);
  assert.equal(encoder.encoded.length, 62);
  assert.equal(encoder.encoded[61].options.keyFrame, true);
  assert.equal(onDemand.closed, 1);
  await source.stop();
});

test('source handles missing WebCodecs, denied capture and unsupported H.264 gracefully', async () => {
  const missing = makeSourceHarness({ EncoderImpl: null });
  const noEncoder = bridge.initSource(missing.doc, missing.options);
  assert.equal(noEncoder.state, 'unsupported');
  assert.match(noEncoder.statusMessage, /VideoEncoder/i);
  missing.doc.getElementById('videoSourceStart').click();
  await flush();
  assert.equal(missing.mediaCalls.length, 0);
  assert.equal(missing.Socket.instances.length, 0);

  const unsupportedHarness = makeSourceHarness();
  unsupportedHarness.Encoder.supported = false;
  const unsupported = bridge.initSource(unsupportedHarness.doc, unsupportedHarness.options);
  unsupportedHarness.doc.getElementById('videoSourceStart').click();
  await flush();
  assert.equal(unsupportedHarness.mediaCalls.length, 1);
  assert.equal(unsupportedHarness.track.stopped, 1);
  assert.equal(unsupportedHarness.Encoder.instances.length, 0);
  assert.equal(unsupportedHarness.Socket.instances.length, 0);
  assert.equal(unsupported.state, 'unsupported');
  assert.match(unsupported.statusMessage, /avc1\.42E01F/i);

  const deniedHarness = makeSourceHarness({
    mediaDevices: {
      getDisplayMedia: async () => {
        const error = new Error('Permission denied');
        error.name = 'NotAllowedError';
        throw error;
      },
    },
  });
  const denied = bridge.initSource(deniedHarness.doc, deniedHarness.options);
  deniedHarness.doc.getElementById('videoSourceStart').click();
  await flush();
  assert.equal(deniedHarness.Socket.instances.length, 0);
  assert.equal(deniedHarness.Encoder.instances.length, 0);
  assert.equal(denied.state, 'idle');
  assert.match(denied.statusMessage, /cancelled/i);
});

test('source refuses cross-origin endpoints before requesting screen capture', async () => {
  const h = makeSourceHarness({ endpoint: 'wss://evil.example/api/v1/video/source' });
  const source = bridge.initSource(h.doc, h.options);
  h.doc.getElementById('videoSourceStart').click();
  await flush();
  assert.equal(h.mediaCalls.length, 0);
  assert.equal(h.Socket.instances.length, 0);
  assert.equal(source.state, 'unavailable');
  assert.match(source.statusMessage, /same-origin/i);
});

test('module source stays dependency-free and excludes unsafe DOM or storage APIs', () => {
  const source = fs.readFileSync(path.join(__dirname, 'video-bridge.js'), 'utf8');
  for (const forbidden of ['innerHTML', 'localStorage', 'sessionStorage', 'indexedDB', 'document.cookie', 'console.']) {
    assert.equal(source.includes(forbidden), false, `unexpected ${forbidden}`);
  }
  assert.match(source, /not wired yet/i);
});

test('source withholds queued deltas after a drop until a keyframe is sent', async () => {
  const sockets = [];
  const encoders = [];
  class Socket {
    constructor() { this.readyState = 1; this.bufferedAmount = 0; this.sent = []; sockets.push(this); }
    send(packet) { this.sent.push(packet); }
    close() {}
  }
  class Encoder {
    constructor(init) { this.init = init; encoders.push(this); }
    configure() {}
    encode() {}
    close() {}
  }
  const track = { stop() {} };
  const source = require('./video-bridge.js').createSource({
    EncoderImpl: Encoder,
    WebSocketImpl: Socket,
    location: { href: 'http://device/' },
    mediaDevices: { getDisplayMedia: async () => ({ getVideoTracks: () => [track], getTracks: () => [track] }) },
    MediaStreamTrackProcessor: class {
      constructor() {
        this.readable = { getReader: () => ({ read: () => new Promise(() => {}), cancel() {} }) };
      }
    },
  });
  await source.start();
  const emit = (type) => encoders[0].init.output({ type, timestamp: 1, byteLength: 1, copyTo: (out) => { out[0] = 1; } });
  sockets[0].bufferedAmount = 600 * 1024;
  emit('delta');
  sockets[0].bufferedAmount = 0;
  emit('delta');
  assert.equal(sockets[0].sent.length, 0);
  emit('key');
  emit('delta');
  assert.equal(sockets[0].sent.length, 2);
  await source.stop();
});

test('stop during an earlier flush still stops the newer source session', async () => {
  const encoders = [];
  const tracks = [];
  class Socket {
    constructor() { this.readyState = 1; }
    close() {}
  }
  class Encoder {
    constructor() { this.state = 'configured'; encoders.push(this); }
    configure() {}
    flush() { return new Promise((resolve) => { this.finishFlush = resolve; }); }
    close() { this.state = 'closed'; }
  }
  const source = require('./video-bridge.js').createSource({
    EncoderImpl: Encoder,
    WebSocketImpl: Socket,
    location: { href: 'http://device/' },
    mediaDevices: {
      getDisplayMedia: async () => {
        const track = { stopped: false, stop() { this.stopped = true; } };
        tracks.push(track);
        return { getVideoTracks: () => [track], getTracks: () => [track] };
      },
    },
    MediaStreamTrackProcessor: class {
      constructor() {
        this.readable = { getReader: () => ({ read: () => new Promise(() => {}), cancel() {} }) };
      }
    },
  });
  await source.start();
  const first = source.stop();
  await source.start();
  const second = source.stop('hidden');
  assert.equal(tracks[1].stopped, true);
  encoders[0].finishFlush();
  encoders[1].finishFlush();
  await Promise.all([first, second]);
  assert.match(source.statusMessage, /page was hidden/);
});

test('sink reconnect after a refusal closes the previous decoder', () => {
  const decoders = [];
  class Decoder {
    constructor() { this.state = 'configured'; decoders.push(this); }
    configure() {}
    close() { this.state = 'closed'; }
  }
  const sink = require('./video-bridge.js').createSink({
    DecoderImpl: Decoder,
    ChunkImpl: class {},
    WebSocketImpl: class { close() {} },
    location: { href: 'http://device/' },
    canvas: { getContext: () => ({ drawImage() {} }) },
  });
  sink.connect();
  sink.handleSocketMessage('503');
  sink.connect();
  assert.equal(decoders[0].state, 'closed');
  sink.disconnect();
});

test('sink connect validation failure still closes stale socket and decoder', () => {
  const decoders = [];
  const sockets = [];
  class Decoder {
    constructor() { this.state = 'configured'; this.closed = 0; decoders.push(this); }
    configure() {}
    close() { this.closed += 1; this.state = 'closed'; }
  }
  class Socket {
    constructor(url) {
      this.url = url;
      this.readyState = 1;
      this.closed = 0;
      this.onopen = null;
      this.onmessage = null;
      this.onerror = null;
      this.onclose = null;
      sockets.push(this);
    }
    close() { this.closed += 1; }
  }
  const options = {
    DecoderImpl: Decoder,
    ChunkImpl: class {},
    WebSocketImpl: Socket,
    location: { href: 'http://device/' },
    canvas: { getContext: () => ({ drawImage() {} }) },
    endpoint: '/api/v1/video/mirror',
  };
  const sink = bridge.createSink(options);
  assert.equal(sink.connect(), true);
  const firstDecoder = decoders[0];
  const firstSocket = sockets[0];
  sink.handleSocketMessage('503');
  assert.equal(sink.state, 'unavailable');
  assert.equal(firstDecoder.closed, 0, 'fake close did not fire onclose, leaving a stale session');
  options.endpoint = 'wss://evil.example/api/v1/video/mirror';
  assert.equal(sink.connect(), false);
  assert.equal(sink.state, 'unavailable');
  assert.match(sink.statusMessage, /same-origin/i);
  assert.equal(firstDecoder.closed, 1);
  assert.ok(firstSocket.closed >= 1);
  assert.equal(firstSocket.onclose, null);
  assert.equal(decoders.length, 1);
  assert.equal(sockets.length, 1);
});

test('sink ignores decoder errors from a retired decoder generation', () => {
  const decoders = [];
  const sockets = [];
  class Decoder {
    constructor(init) { this.init = init; this.state = 'configured'; this.closed = 0; decoders.push(this); }
    configure() {}
    close() { this.closed += 1; this.state = 'closed'; }
  }
  class Socket {
    constructor() { this.readyState = 1; this.closed = 0; sockets.push(this); }
    close() { this.closed += 1; }
  }
  const sink = bridge.createSink({
    DecoderImpl: Decoder,
    ChunkImpl: class {},
    WebSocketImpl: Socket,
    location: { href: 'http://device/' },
    canvas: { getContext: () => ({ drawImage() {} }) },
  });
  assert.equal(sink.connect(), true);
  sink.disconnect();
  assert.equal(sink.connect(), true);
  assert.equal(decoders.length, 2);
  const statusBefore = sink.statusMessage;
  decoders[0].init.error(new Error('late error from retired decoder'));
  assert.equal(sink.state, 'connecting');
  assert.equal(sink.statusMessage, statusBefore);
  assert.equal(decoders[1].closed, 0);
  assert.equal(sockets[1].closed, 0);
  decoders[1].init.error(new Error('current decoder failed'));
  assert.equal(sink.state, 'unavailable');
  assert.equal(decoders[1].closed, 1);
  sink.disconnect();
});

test('source drops frames when encoder.encodeQueueSize exceeds the safe queue', async () => {
  const h = makeSourceHarness({ maxEncodeQueue: 2 });
  const source = bridge.initSource(h.doc, h.options);
  h.doc.getElementById('videoSourceStart').click();
  await flush();
  h.Socket.instances[0].emitOpen();
  const encoder = h.Encoder.instances[0];
  const reader = h.Processor.instances[0].reader;

  encoder.encodeQueueSize = 3;
  const dropped = { closed: 0, close() { this.closed += 1; } };
  reader.push(dropped);
  await flush(1);
  assert.equal(encoder.encoded.length, 0);
  assert.equal(dropped.closed, 1);
  assert.equal(source.stats.framesDropped, 1);
  assert.equal(source.stats.pendingKeyframe, true);

  encoder.encodeQueueSize = 2;
  const accepted = { closed: 0, close() { this.closed += 1; } };
  reader.push(accepted);
  await flush(1);
  assert.equal(encoder.encoded.length, 1);
  assert.equal(encoder.encoded[0].options.keyFrame, true);
  assert.equal(accepted.closed, 1);
  assert.equal(source.stats.framesDropped, 1);
  await source.stop();
});

test('video bridge panel mounts click-to-start and clamps source inputs', async () => {
  const h = makeSourceHarness();
  h.doc.getElementById('videoBridge');
  h.doc.getElementById('videoMirrorCanvas').getContext = () => ({ drawImage() {} });
  const Decoder = makeDecoderClass();
  const Socket = makeSocketClass();
  const width = h.doc.getElementById('videoSourceWidth');
  const height = h.doc.getElementById('videoSourceHeight');
  const fps = h.doc.getElementById('videoSourceFps');
  const bitrate = h.doc.getElementById('videoSourceBitrate');
  width.value = '4000';
  height.value = '2000';
  fps.value = '120';
  bitrate.value = '99999999';
  const mounted = bridge.initVideoBridge(h.doc, {
    sink: {
      location: h.options.location,
      WebSocketImpl: Socket,
      DecoderImpl: Decoder,
      ChunkImpl: FakeEncodedVideoChunk,
    },
    source: h.options,
  });
  assert.deepEqual(mounted.readConfig(), {
    width: 1280, height: 720, fps: 30, bitrateBps: 8000000,
  });
  assert.equal(Decoder.instances.length, 0);
  assert.equal(Socket.instances.length, 0);
  assert.equal(h.Encoder.instances.length, 0);
  assert.equal(h.Socket.instances.length, 0);
  for (const fn of width.listeners.get('change')) fn({ type: 'change' });
  assert.equal(width.value, '1280');
  assert.equal(height.value, '720');
  assert.equal(fps.value, '30');
  assert.equal(bitrate.value, '8000000');

  h.doc.getElementById('videoSourceStart').click();
  await flush();
  assert.equal(h.Encoder.instances.length, 1);
  assert.equal(h.Encoder.instances[0].config.width, 1280);
  assert.equal(h.Encoder.instances[0].config.height, 720);
  assert.equal(h.Encoder.instances[0].config.framerate, 30);
  assert.equal(h.Encoder.instances[0].config.bitrate, 8000000);
  assert.equal(Decoder.instances.length, 0);
  assert.equal(Socket.instances.length, 0);
  await mounted.dispose();
});

test('admin page imports video-bridge and keeps the panel collapsed and default off', () => {
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  const entry = fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8');
  assert.match(entry, /import "\.\/video-bridge\.js";/);
  assert.match(html, /<details id="videoBridge" class="technical-details">/);
  assert.match(html, /<summary class="details-label">Experimental video bridge<\/summary>/);
  for (const id of [
    'videoMirrorStart', 'videoMirrorStop', 'videoMirrorCanvas', 'videoMirrorStatus',
    'videoSourceStart', 'videoSourceStop', 'videoSourceStatus',
    'videoSourceWidth', 'videoSourceHeight', 'videoSourceFps', 'videoSourceBitrate',
  ]) {
    assert.ok(html.includes(`id="${id}"`), `missing ${id}`);
  }
  assert.match(html, /id="videoSourceWidth"[^>]*max="1280"/);
  assert.match(html, /id="videoSourceHeight"[^>]*max="720"/);
  assert.match(html, /id="videoSourceFps"[^>]*max="30"/);
  assert.match(html, /id="videoSourceBitrate"[^>]*max="8000000"/);
  assert.match(html, /\/api\/v1\/video\/mirror/);
  assert.match(html, /\/api\/v1\/video\/source/);
});
