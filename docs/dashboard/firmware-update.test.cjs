'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const nodeCrypto = require('node:crypto');
const firmware = require('./firmware-update.js');

class Element {
  constructor(tag = 'div') {
    this.tagName = tag;
    this.children = [];
    this.textContent = '';
    this.className = '';
    this.attributes = {};
    this.events = new Map();
    this.hidden = false;
    this.disabled = false;
    this.value = '';
    this.checked = false;
    this.files = [];
    this.open = false;
  }
  append(...children) { this.children.push(...children); }
  replaceChildren() { this.children = []; }
  setAttribute(name, value) { this.attributes[name] = value; }
  removeAttribute(name) { delete this.attributes[name]; }
  addEventListener(name, cb) { this.events.set(name, cb); }
  click() { return this.events.get('click')?.({ preventDefault() {} }); }
  set innerHTML(_) { throw new Error('Unsafe HTML assignment'); }
}
function document() {
  const nodes = new Map();
  const events = new Map();
  return {
    hidden: false,
    createElement: (tag) => new Element(tag),
    getElementById(id) {
      if (!nodes.has(id)) {
        const node = new Element('div');
        node.id = id;
        nodes.set(id, node);
      }
      return nodes.get(id);
    },
    addEventListener(name, cb) { events.set(name, cb); },
    events,
  };
}
function fakeTimers() {
  let next = 1;
  const scheduled = new Map();
  return {
    scheduled,
    setTimeout(fn, ms) {
      const id = next++;
      scheduled.set(id, { fn, ms });
      return id;
    },
    clearTimeout(id) { scheduled.delete(id); },
    pending(ms) {
      return [...scheduled.values()].filter((item) => item.ms === ms);
    },
    run(ms) {
      for (const [id, item] of [...scheduled.entries()]) {
        if (item.ms !== ms) continue;
        scheduled.delete(id);
        item.fn();
      }
    },
  };
}
function response(body, status = 200, headers = {}) {
  const raw = body === undefined ? '' : (typeof body === 'string' ? body : JSON.stringify(body));
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: (name) => headers[String(name).toLowerCase()] ?? null },
    text: async () => raw,
  };
}
function makeCrypto(calls = []) {
  return {
    subtle: {
      async digest(algorithm, bytes) {
        calls.push([algorithm, bytes]);
        const digest = nodeCrypto.createHash('sha256').update(Buffer.from(bytes)).digest();
        return digest.buffer.slice(digest.byteOffset, digest.byteOffset + digest.byteLength);
      },
    },
  };
}
function fitBytes(length = 64) {
  const bytes = new Uint8Array(length);
  bytes.set([0xD0, 0x0D, 0xFE, 0xED], 0);
  bytes[4] = (length >>> 24) & 0xff;
  bytes[5] = (length >>> 16) & 0xff;
  bytes[6] = (length >>> 8) & 0xff;
  bytes[7] = length & 0xff;
  return bytes;
}
function makeFile(name, bytes, options = {}) {
  let reads = 0;
  return {
    name,
    size: options.size ?? (bytes ? bytes.byteLength : 0),
    async arrayBuffer() {
      reads += 1;
      if (options.failRead) throw new Error('read failed');
      return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
    },
    get reads() { return reads; },
  };
}
async function flush() {
  for (let i = 0; i < 6; i += 1) await new Promise((resolve) => setImmediate(resolve));
}
const sha = (bytes) => nodeCrypto.createHash('sha256').update(Buffer.from(bytes)).digest('hex');
const statusFixture = (overrides = {}) => ({
  schema_version: 1,
  state: 'idle',
  ota_enabled: false,
  active_slot: 'fit_a',
  target_slot: 'fit_b',
  boot_attempts: 0,
  error: null,
  ...overrides,
});
function allText(node, out = []) {
  if (node.textContent) out.push(node.textContent);
  for (const child of node.children || []) allText(child, out);
  return out.join(' ');
}
function setup(options = {}) {
  const doc = options.doc || document();
  const timers = options.timers || fakeTimers();
  const cryptoCalls = [];
  const crypto = options.crypto !== undefined ? options.crypto : makeCrypto(cryptoCalls);
  let now = options.now ?? 1000;
  const calls = [];
  const handler = options.handler || (async (url, opts) => {
    if (url === firmware.STATUS_URL) return response(options.status || statusFixture(), options.statusCode ?? 200);
    throw new Error(`unexpected ${opts?.method || 'GET'} ${url}`);
  });
  const transport = async (url, opts = {}) => {
    calls.push([url, opts]);
    return handler(url, opts, calls);
  };
  const service = firmware.init(doc, transport, {
    timers,
    crypto,
    clock: () => now,
  });
  return {
    doc, timers, crypto, cryptoCalls, calls, service,
    advance: (ms) => { now += ms; },
    el: (id) => doc.getElementById(id),
  };
}
async function prepareValid(ctx, version = '2026.12.31', bytes = fitBytes(), allowDowngrade = false) {
  const file = makeFile('firmware.fit', bytes);
  const input = ctx.el('firmwareUpdateFile');
  input.files = [file];
  input.events.get('change')();
  await flush();
  const versionInput = ctx.el('firmwareUpdateVersion');
  versionInput.value = version;
  versionInput.events.get('input')();
  const allowInput = ctx.el('firmwareUpdateAllowDowngrade');
  allowInput.checked = allowDowngrade;
  return file;
}

test('strict firmware status DTO accepts the documented shape and rejects unsafe payloads', () => {
  const good = statusFixture({ state: 'pending_reboot', ota_enabled: true, error: 'hash_mismatch' });
  assert.deepEqual(firmware.validateStatus(JSON.stringify(good)), good);
  const minimal = statusFixture({ active_slot: null, target_slot: null });
  delete minimal.schema_version;
  assert.deepEqual(firmware.validateStatus(JSON.stringify(minimal)), minimal);
  const corruptions = [
    (d) => { d.schema_version = 2; },
    (d) => { d.state = 'rebooting'; },
    (d) => { d.ota_enabled = 'true'; },
    (d) => { d.active_slot = 'fit_c'; },
    (d) => { d.target_slot = '../x'; },
    (d) => { d.boot_attempts = -1; },
    (d) => { d.boot_attempts = 256; },
    (d) => { d.boot_attempts = 1.5; },
    (d) => { d.error = 'SECRET /etc/passwd'; },
    (d) => { d.error = ''; },
    (d) => { d.path = '/etc/passwd'; },
    (d) => { delete d.ota_enabled; },
  ];
  for (const corrupt of corruptions) {
    const data = statusFixture(); corrupt(data);
    assert.throws(() => firmware.validateStatus(JSON.stringify(data)), /Invalid firmware update status/);
  }
  for (const raw of ['', 'null', '[]', '{"secret":"x"}', 'x'.repeat(5000)]) {
    assert.throws(() => firmware.validateStatus(raw), /Invalid firmware update status/);
  }
});

test('version, FIT header and manifest helpers enforce the local contract', () => {
  assert.equal(firmware.versionProblem('2026.12.31'), null);
  assert.equal(firmware.versionProblem('build-1_2+3 beta'), null);
  for (const bad of ['', ' ', '..bad', 'x..y', '-leading', 'a'.repeat(65), 'bad/name', 'bad\nname']) {
    assert.notEqual(firmware.versionProblem(bad), null, bad);
  }
  const bytes = fitBytes();
  assert.equal(firmware.fitProblem(bytes), null);
  assert.match(firmware.fitProblem(new Uint8Array(20)), /40-byte FIT header/);
  assert.match(firmware.fitProblem(new Uint8Array(firmware.MAX_BYTES + 1)), /16 MiB/);
  const badMagic = fitBytes(); badMagic[0] = 0;
  assert.match(firmware.fitProblem(badMagic), /0xD00DFEED/);
  assert.deepEqual(firmware.buildManifest({
    version: '2026.12.31', sha256: sha(bytes), allow_downgrade: true,
  }), {
    schema_version: 1,
    board: 'catplay,v851se-yunlian',
    version: '2026.12.31',
    sha256: sha(bytes),
    allow_downgrade: true,
  });
  assert.deepEqual(Object.keys(firmware.buildManifest({
    version: '2026.12.31', sha256: sha(bytes), allow_downgrade: false,
  })), ['schema_version', 'board', 'version', 'sha256', 'allow_downgrade']);
});

test('pure-JS SHA-256 fallback matches Node for empty, short, multi-block and high-bit inputs', async () => {
  const vectors = [
    new Uint8Array(0),
    new TextEncoder().encode('abc'),
    new Uint8Array(64),
    new TextEncoder().encode('abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq'),
    new TextEncoder().encode('a'.repeat(200)),
    Uint8Array.from({ length: 257 }, (_, index) => (index * 73 + 0x80) & 0xff),
  ];
  for (const bytes of vectors) {
    const expected = sha(bytes);
    assert.equal(firmware.sha256HexPure(bytes), expected);
    assert.equal(await firmware.sha256Hex(bytes, {}), expected);
    assert.equal(await firmware.sha256Hex(bytes, { subtle: {} }), expected);
    assert.equal(await firmware.sha256Hex(bytes, null), expected);
  }
  const high = Uint8Array.from([0xff, 0x80, 0xfe, 0x7f, 0x00, 0xaa, 0x55, 0x01]);
  assert.equal(firmware.sha256HexPure(high), sha(high));
  assert.equal(await firmware.sha256Hex(high, {
    subtle: { async digest() { throw new Error('unavailable'); } },
  }), sha(high));
});

test('file selection rejects oversized, wrong-extension, short and wrong-magic images before upload; valid image hashes locally', async () => {
  const ctx = setup({ statusCode: 404, status: response('unavailable', 404) });
  await flush();
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /not reported/);
  assert.equal(ctx.el('firmwareUpdateStatus').children.length, 6);
  assert.match(allText(ctx.el('firmwareUpdateStatus')), /Unknown/);
  const input = ctx.el('firmwareUpdateFile');
  const uploadsBefore = ctx.calls.filter(([url, opts]) => url === firmware.UPDATE_URL && opts.method === 'POST').length;

  const oversized = makeFile('big.fit', new Uint8Array(0), { size: firmware.MAX_BYTES + 1 });
  input.files = [oversized];
  input.events.get('change')();
  await flush();
  assert.equal(oversized.reads, 0, 'oversized files must be rejected before reading');
  assert.match(ctx.el('firmwareUpdateFileMessage').textContent, /16 MiB \(16777216 bytes\)/);
  assert.equal(ctx.service.prepared(), null);

  const wrongExt = makeFile('firmware.img', fitBytes());
  input.files = [wrongExt];
  input.events.get('change')();
  await flush();
  assert.equal(wrongExt.reads, 0);
  assert.match(ctx.el('firmwareUpdateFileMessage').textContent, /\.itb, \.fit or \.bin/);

  const tiny = makeFile('tiny.fit', new Uint8Array(10));
  input.files = [tiny];
  input.events.get('change')();
  await flush();
  assert.equal(tiny.reads, 0);
  assert.match(ctx.el('firmwareUpdateFileMessage').textContent, /40-byte FIT header/);

  const badMagic = makeFile('bad.fit', new Uint8Array(64));
  input.files = [badMagic];
  input.events.get('change')();
  await flush();
  assert.equal(badMagic.reads, 1);
  assert.match(ctx.el('firmwareUpdateFileMessage').textContent, /0xD00DFEED/);
  assert.equal(ctx.service.prepared(), null);

  const goodBytes = fitBytes(128);
  const good = await prepareValid(ctx, '2026.12.31', goodBytes);
  assert.equal(good.reads, 1);
  assert.equal(ctx.service.prepared().byte_len, goodBytes.byteLength);
  assert.equal(ctx.service.prepared().sha256, sha(goodBytes));
  assert.equal(ctx.cryptoCalls.length, 1);
  assert.equal(ctx.cryptoCalls[0][0], 'SHA-256');
  assert.ok(ctx.cryptoCalls[0][1] instanceof Uint8Array);
  assert.ok(ctx.el('firmwareUpdateFileMessage').textContent.includes(sha(goodBytes)));
  assert.equal(ctx.el('firmwareUploadButton').disabled, false);
  ctx.el('firmwareUpdateVersion').value = '../bad';
  ctx.el('firmwareUpdateVersion').events.get('input')();
  assert.equal(ctx.el('firmwareUploadButton').disabled, true);
  assert.equal(ctx.calls.filter(([url, opts]) => url === firmware.UPDATE_URL && opts.method === 'POST').length, uploadsBefore);
});

test('missing crypto.subtle falls back to pure-JS SHA-256 and still prepares upload', async () => {
  const bytes = fitBytes(128);
  const ctx = setup({ statusCode: 404, status: response('unavailable', 404), crypto: {} });
  await flush();
  const input = ctx.el('firmwareUpdateFile');
  input.files = [makeFile('firmware.fit', bytes)];
  input.events.get('change')();
  await flush();
  const prepared = ctx.service.prepared();
  assert.ok(prepared);
  assert.equal(prepared.sha256, sha(bytes));
  assert.equal(prepared.byte_len, bytes.byteLength);
  assert.match(ctx.el('firmwareUpdateFileMessage').textContent, new RegExp(sha(bytes)));
  assert.doesNotMatch(ctx.el('firmwareUpdateFileMessage').textContent, /HTTPS|localhost|unavailable/i);
  assert.equal(ctx.calls.filter(([url]) => url === firmware.UPDATE_URL).length, 0);
  ctx.el('firmwareUpdateVersion').value = '2026.12.31';
  ctx.el('firmwareUpdateVersion').events.get('input')();
  assert.equal(ctx.el('firmwareUploadButton').disabled, false);
});

test('upload is click-only, same-origin, strict manifest header, and never automatic', async () => {
  const bytes = fitBytes(96);
  const ctx = setup({
    status: statusFixture({ ota_enabled: true, state: 'idle' }),
    handler: async (url, opts) => {
      if (url === firmware.STATUS_URL) return response(statusFixture({ ota_enabled: true, state: 'idle' }));
      if (url === firmware.UPDATE_URL) return response({ status: 'pending_reboot', slot: 'fit_b', boot_attempts: 0 }, 202);
      throw new Error(`unexpected ${opts.method} ${url}`);
    },
  });
  await flush();
  const file = await prepareValid(ctx, '2026.12.31', bytes);
  assert.equal(file.name, 'firmware.fit');
  assert.equal(ctx.el('firmwareUpdateAllowDowngrade').checked, false);
  assert.equal(ctx.calls.filter(([, opts]) => opts.method === 'POST').length, 0, 'selecting/hashing must not upload');
  ctx.el('firmwareUploadButton').click();
  await flush();
  const uploads = ctx.calls.filter(([url]) => url === firmware.UPDATE_URL);
  assert.equal(uploads.length, 1);
  const [, opts] = uploads[0];
  assert.equal(opts.method, 'POST');
  assert.equal(opts.mode, 'same-origin');
  assert.equal(opts.credentials, 'same-origin');
  assert.equal(opts.cache, 'no-store');
  assert.equal(opts.redirect, 'error');
  assert.equal(opts.headers['Content-Type'], 'application/octet-stream');
  assert.equal(opts.headers['X-CatPlay-Action'], '1');
  const manifest = JSON.parse(opts.headers['X-CatPlay-Firmware-Manifest']);
  assert.deepEqual(manifest, {
    schema_version: 1,
    board: 'catplay,v851se-yunlian',
    version: '2026.12.31',
    sha256: sha(bytes),
    allow_downgrade: false,
  });
  assert.deepEqual(Object.keys(manifest), [
    'schema_version', 'board', 'version', 'sha256', 'allow_downgrade',
  ]);
  assert.ok(opts.body instanceof Uint8Array);
  assert.equal(opts.body.byteLength, bytes.byteLength);
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /Upload accepted \(pending_reboot\)/);
  assert.equal(ctx.el('firmwareRebootButton').disabled, false);
  assert.equal(ctx.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 0, 'upload must never reboot');
  assert.equal(ctx.service.prepared(), null);
  assert.equal(ctx.el('firmwareUpdateFile').value, '');

  // The downgrade override is explicit and only affects a later upload.
  ctx.el('firmwareStatusRefresh').click();
  await flush();
  await prepareValid(ctx, '2026.12.31', bytes, true);
  ctx.el('firmwareUploadButton').click();
  await flush();
  const second = ctx.calls.filter(([url]) => url === firmware.UPDATE_URL)[1];
  assert.equal(JSON.parse(second[1].headers['X-CatPlay-Firmware-Manifest']).allow_downgrade, true);
});

test('503 ota_disabled is stated clearly and disables writes; downgrade/busy errors stay bounded', async () => {
  let mode = 'disabled';
  const ctx = setup({
    statusCode: 404,
    handler: async (url) => {
      if (url === firmware.STATUS_URL) return response('missing', 404);
      if (mode === 'disabled') return response({ error: 'ota_disabled' }, 503);
      if (mode === 'downgrade') return response({ error: 'downgrade_requires_override', warning: 'allow_downgrade_required' }, 409);
      if (mode === 'busy') return response({ error: 'ota_busy' }, 409);
      return response({ error: 'SECRET' }, 500);
    },
  });
  await flush();
  await prepareValid(ctx, '2026.12.31', fitBytes());
  ctx.el('firmwareUploadButton').click();
  await flush();
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /503 ota_disabled/);
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /Local provisioning is required/);
  assert.match(allText(ctx.el('firmwareUpdateStatus')), /Disabled \(ota_disabled\)/);
  assert.equal(ctx.el('firmwareUploadButton').disabled, true);
  assert.equal(ctx.el('firmwareRebootButton').disabled, true);

  // A fresh explicit status with writes enabled recovers; a later downgrade
  // or busy response is not echoed raw and does not retry automatically.
  const ctx2 = setup({
    status: statusFixture({ ota_enabled: true, state: 'idle' }),
    handler: async (url) => {
      if (url === firmware.STATUS_URL) return response(statusFixture({ ota_enabled: true, state: 'idle' }));
      if (mode === 'downgrade') return response({ error: 'downgrade_requires_override' }, 409);
      return response({ error: 'ota_busy' }, 409);
    },
  });
  mode = 'downgrade';
  await flush();
  await prepareValid(ctx2, '2026.12.31', fitBytes());
  ctx2.el('firmwareUploadButton').click();
  await flush();
  assert.match(ctx2.el('firmwareUpdateMessage').textContent, /Allow downgrade/);
  assert.equal(ctx2.calls.filter(([url]) => url === firmware.UPDATE_URL).length, 1);
  mode = 'busy';
  ctx2.el('firmwareUploadButton').click();
  await flush();
  assert.match(ctx2.el('firmwareUpdateMessage').textContent, /already active or pending reboot/);
  assert.equal(ctx2.calls.filter(([url]) => url === firmware.UPDATE_URL).length, 2);
  assert.doesNotMatch(ctx2.el('firmwareUpdateMessage').textContent, /SECRET/);
});

test('503 reboot_unavailable and 409 not_persisted_in_recovery are mapped clearly', async () => {
  const rebootCtx = setup({
    status: statusFixture({ ota_enabled: true, state: 'pending_reboot' }),
    handler: async (url) => {
      if (url === firmware.STATUS_URL) {
        return response(statusFixture({ ota_enabled: true, state: 'pending_reboot' }));
      }
      if (url === firmware.REBOOT_URL) return response({ error: 'reboot_unavailable' }, 503);
      throw new Error('unexpected');
    },
  });
  await flush();
  rebootCtx.el('firmwareRebootButton').click();
  await flush();
  rebootCtx.el('firmwareRebootButton').click();
  await flush();
  assert.match(rebootCtx.el('firmwareUpdateMessage').textContent, /not provisioned/);
  assert.match(rebootCtx.el('firmwareUpdateMessage').textContent, /503 reboot_unavailable/);
  assert.doesNotMatch(rebootCtx.el('firmwareUpdateMessage').textContent, /Try again later/);
  rebootCtx.service.stop();

  const recoveryCtx = setup({
    status: statusFixture({ ota_enabled: true, state: 'idle' }),
    handler: async (url) => {
      if (url === firmware.STATUS_URL) {
        return response(statusFixture({ ota_enabled: true, state: 'idle' }));
      }
      if (url === firmware.UPDATE_URL) return response({ error: 'not_persisted_in_recovery' }, 409);
      throw new Error('unexpected');
    },
  });
  await flush();
  await prepareValid(recoveryCtx, '2026.12.31', fitBytes());
  recoveryCtx.el('firmwareUploadButton').click();
  await flush();
  assert.match(recoveryCtx.el('firmwareUpdateMessage').textContent, /recovery mode/);
  assert.match(recoveryCtx.el('firmwareUpdateMessage').textContent, /409 not_persisted_in_recovery/);
  recoveryCtx.service.stop();
});

test('status 404/503 on older firmware is calm and no polling starts; idle status never polls', async () => {
  for (const [code, body, expected] of [
    [404, 'missing', /not reported/],
    [503, { error: 'ota_unavailable' }, /unavailable on this firmware \(503\)/],
  ]) {
    const ctx = setup({ handler: async (url) => {
      if (url === firmware.STATUS_URL) return response(body, code);
      throw new Error('unexpected');
    } });
    await flush();
    assert.match(ctx.el('firmwareUpdateMessage').textContent, expected);
    assert.equal(ctx.timers.pending(1500).length, 0);
    assert.equal(ctx.el('firmwareRebootButton').disabled, true);
    assert.equal(ctx.calls.filter(([url]) => url === firmware.STATUS_URL).length, 1);
    ctx.service.stop();
  }
  const disabled = setup({ handler: async (url) => {
    if (url === firmware.STATUS_URL) return response({ error: 'ota_disabled' }, 503);
    throw new Error('unexpected');
  } });
  await flush();
  assert.match(disabled.el('firmwareUpdateMessage').textContent, /503 ota_disabled/);
  assert.equal(disabled.el('firmwareUploadButton').disabled, true);
  assert.equal(disabled.el('firmwareRebootButton').disabled, true);
  disabled.service.stop();

  const idle = setup({ status: statusFixture({ ota_enabled: true, state: 'idle' }) });
  await flush();
  assert.equal(idle.timers.pending(1500).length, 0, 'idle status must not start background polling');
  assert.equal(idle.el('firmwareUpdateMessage').textContent, 'Firmware update status is current. OTA writes are enabled.');
  const before = idle.calls.length;
  idle.el('firmwareStatusRefresh').click();
  await flush();
  assert.equal(idle.calls.length, before + 1);
  assert.equal(idle.calls.at(-1)[0], firmware.STATUS_URL);
  assert.equal(idle.calls.at(-1)[1].method, 'GET');
  assert.equal(idle.calls.at(-1)[1].cache, 'no-store');
  assert.equal(idle.calls.at(-1)[1].credentials, 'same-origin');
  idle.service.stop();
});

test('active status polls only while active and stops at pending_reboot', async () => {
  const states = ['uploading', 'verifying', 'pending_reboot'];
  let index = 0;
  const ctx = setup({ handler: async (url) => {
    if (url === firmware.STATUS_URL) {
      return response(statusFixture({
        ota_enabled: true,
        state: states[index],
        active_slot: 'fit_a',
        target_slot: 'fit_b',
        boot_attempts: index === 2 ? 0 : 0,
      }));
    }
    throw new Error(`unexpected ${url}`);
  } });
  await flush();
  assert.equal(ctx.service.state().state, 'uploading');
  assert.match(allText(ctx.el('firmwareUpdateStatus')), /Uploading \(uploading\)/);
  assert.equal(ctx.timers.pending(1500).length, 1);
  index = 1;
  ctx.timers.run(1500);
  await flush();
  assert.equal(ctx.service.state().state, 'verifying');
  assert.equal(ctx.calls.filter(([url]) => url === firmware.STATUS_URL).length, 2);
  assert.equal(ctx.timers.pending(1500).length, 1);
  index = 2;
  ctx.timers.run(1500);
  await flush();
  assert.equal(ctx.service.state().state, 'pending_reboot');
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /pending_reboot/);
  assert.equal(ctx.timers.pending(1500).length, 0, 'pending_reboot must stop polling');
  assert.equal(ctx.el('firmwareRebootButton').disabled, false);
  assert.equal(ctx.calls.filter(([url]) => url === firmware.STATUS_URL).length, 3);
  ctx.service.stop();
});

test('reboot requires pending_reboot, two clicks and never happens automatically', async () => {
  const ctx = setup({
    status: statusFixture({ ota_enabled: true, state: 'pending_reboot', active_slot: 'fit_a', target_slot: 'fit_b' }),
    handler: async (url, opts) => {
      if (url === firmware.STATUS_URL) {
        return response(statusFixture({ ota_enabled: true, state: 'pending_reboot', active_slot: 'fit_a', target_slot: 'fit_b' }));
      }
      if (url === firmware.REBOOT_URL) return response({ status: 'reboot_requested' }, 202);
      throw new Error(`unexpected ${opts.method} ${url}`);
    },
  });
  await flush();
  assert.equal(ctx.el('firmwareRebootButton').disabled, false);
  assert.equal(ctx.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 0, 'pending status must not auto-reboot');
  assert.equal(ctx.el('firmwareRebootButton').textContent, 'Reboot to New Slot');
  ctx.el('firmwareRebootButton').click();
  await flush();
  assert.equal(ctx.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 0, 'first click only confirms');
  assert.equal(ctx.el('firmwareRebootButton').textContent, 'Confirm reboot to new slot');
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /Confirm reboot within 10 seconds/);
  ctx.el('firmwareRebootButton').click();
  await flush();
  const posts = ctx.calls.filter(([url]) => url === firmware.REBOOT_URL);
  assert.equal(posts.length, 1);
  const [, opts] = posts[0];
  assert.equal(opts.method, 'POST');
  assert.equal(opts.mode, 'same-origin');
  assert.equal(opts.credentials, 'same-origin');
  assert.equal(opts.cache, 'no-store');
  assert.equal(opts.redirect, 'error');
  assert.equal(opts.headers['X-CatPlay-Action'], '1');
  assert.equal(opts.headers['Content-Type'], 'application/json');
  assert.equal(opts.body, '{"confirm":true}');
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /Reboot request accepted/);
  assert.equal(ctx.el('firmwareRebootButton').disabled, true);
  ctx.el('firmwareRebootButton').click();
  await flush();
  assert.equal(ctx.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 1);
  ctx.service.stop();
});

test('reboot confirmation expires and the button is disabled unless pending_reboot with writes enabled', async () => {
  let status = statusFixture({ ota_enabled: true, state: 'pending_reboot' });
  const ctx = setup({
    status,
    handler: async (url) => {
      if (url === firmware.STATUS_URL) return response(status);
      if (url === firmware.REBOOT_URL) return response({ error: 'no_pending_update' }, 409);
      throw new Error('unexpected');
    },
  });
  await flush();
  ctx.el('firmwareRebootButton').click();
  await flush();
  assert.equal(ctx.el('firmwareRebootButton').textContent, 'Confirm reboot to new slot');
  ctx.advance(10001);
  ctx.el('firmwareRebootButton').click();
  await flush();
  assert.equal(ctx.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 0, 'expired confirmation must not POST');
  ctx.el('firmwareRebootButton').click();
  await flush();
  const posts = ctx.calls.filter(([url]) => url === firmware.REBOOT_URL);
  assert.equal(posts.length, 1);
  assert.match(ctx.el('firmwareUpdateMessage').textContent, /no pending firmware update/);
  ctx.service.stop();

  const idle = setup({ status: statusFixture({ ota_enabled: true, state: 'idle' }) });
  await flush();
  assert.equal(idle.el('firmwareRebootButton').disabled, true);
  await idle.service.reboot();
  assert.equal(idle.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 0);
  assert.match(idle.el('firmwareUpdateMessage').textContent, /No pending firmware update/);
  idle.service.stop();

  const disabled = setup({ status: statusFixture({ ota_enabled: false, state: 'pending_reboot' }) });
  await flush();
  assert.equal(disabled.el('firmwareRebootButton').disabled, true);
  assert.match(disabled.el('firmwareUpdateMessage').textContent, /503 ota_disabled/);
  await disabled.service.reboot();
  assert.equal(disabled.calls.filter(([url]) => url === firmware.REBOOT_URL).length, 0);
  disabled.service.stop();
});

test('source and HTML keep the panel inert, collapsed and free of unsafe storage/logging sinks', () => {
  const source = fs.readFileSync(path.join(__dirname, 'firmware-update.js'), 'utf8');
  assert.doesNotMatch(source, /innerHTML|localStorage|sessionStorage|document\.cookie|\bconsole\s*\.|\beval\s*\(|\bWebSocket\b/);
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  assert.doesNotMatch(html, /Firmware flashing\/update is not available on this firmware\./);
  assert.match(html, /<details id="firmwareUpdateDetails"[^>]*>/);
  const detailsTag = html.match(/<details id="firmwareUpdateDetails"[^>]*>/)[0];
  assert.doesNotMatch(detailsTag, /\bopen\b/, 'firmware update details must start collapsed');
  assert.match(html, /id="firmwareUpdateFile" type="file" accept="\.itb,\.fit,\.bin,application\/octet-stream"/);
  assert.match(html, /id="firmwareUpdateVersion" type="text" maxlength="64"/);
  assert.match(html, /<input id="firmwareUpdateAllowDowngrade" type="checkbox">/);
  assert.doesNotMatch(html, /id="firmwareUpdateAllowDowngrade"[^>]*checked/);
  assert.match(html, /id="firmwareUpdateDetails"[\s\S]*id="firmwareUpdateMessage"[\s\S]*id="firmwareUploadButton"[\s\S]*id="firmwareRebootButton"/);
  const entry = fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8');
  assert.match(entry, /import "\.\/firmware-update\.js";/);
  const toolchain = fs.readFileSync(path.join(__dirname, 'tests', 'toolchain.test.ts'), 'utf8');
  assert.match(toolchain, /"\.\/firmware-update\.js"/);
});
