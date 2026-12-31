'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { validateStatus, validMac, parsePriority, nameProblem, newId, init } = require('./phone-control.js');

const MAC = 'AA:BB:CC:DD:EE:01';
const STATUS = { id: null, result: 'none', error: null, user_disconnected: false, priority_count: 0, recent_ids: [] };
const reply = (status, body) => ({ ok: status >= 200 && status < 300, status,
  text: async () => typeof body === 'string' ? body : JSON.stringify(body) });
function doc() {
  const map = new Map();
  return { getElementById(id) {
    if (!map.has(id)) map.set(id, { disabled: false, textContent: '', value: '', events: new Map(),
      addEventListener(name, fn) { this.events.set(name, fn); },
      set innerHTML(_value) { throw new Error('unsafe sink'); } });
    return map.get(id);
  } };
}
async function setup({ get = () => reply(200, STATUS), write = () => reply(202, { status: 'queued' }), prefs } = {}) {
  const document = doc(); const calls = []; let now = 1000;
  const fetcher = async (url, options) => {
    calls.push([url, options]);
    return options.method === 'GET' ? get(calls) : write(url, options);
  };
  const service = init(document, fetcher, () => now, prefs, async () => {}, () => 'req-1');
  await service.ready;
  const text = (id) => document.getElementById(id).textContent;
  return { document, calls, service, text, tick: (ms) => { now += ms; },
    writes: () => calls.filter(([, options]) => options.method !== 'GET') };
}

test('status validation accepts the firmware shape and rejects anything else', () => {
  assert.equal(validateStatus(JSON.stringify(STATUS)).result, 'none');
  for (const bad of [{ ...STATUS, extra: 1 }, { ...STATUS, result: 'error' }, { ...STATUS, error: 'failed' },
    { ...STATUS, priority_count: 17 }, { ...STATUS, id: 'a b' }, { ...STATUS, recent_ids: ['<x>'] }, []])
    assert.throws(() => validateStatus(JSON.stringify(bad)), /Invalid/);
});

test('address, priority, name and id rules match the firmware', () => {
  assert.equal(validMac(MAC), true);
  for (const bad of ['', 'AA-BB-CC-DD-EE-01', '00:00:00:00:00:00', 'ff:FF:ff:FF:ff:FF', `${MAC}:02`, 'GG:BB:CC:DD:EE:01'])
    assert.equal(validMac(bad), false, bad);
  assert.deepEqual(parsePriority(''), []);
  assert.deepEqual(parsePriority(` ${MAC}\n\nAA:BB:CC:DD:EE:02 `), [MAC, 'AA:BB:CC:DD:EE:02']);
  assert.equal(parsePriority(`${MAC}\n${MAC.toLowerCase()}`), null);
  assert.equal(parsePriority(Array.from({ length: 17 }, (_, i) => `AA:BB:CC:DD:EE:${String(i + 10)}`).join('\n')), null);
  assert.equal(nameProblem('é'.repeat(16)), null);
  for (const bad of ['', ' x', 'x ', 'é'.repeat(17), 'a\nb', 'a\u202eb', 'a\u200bb', 'a\u2066b'])
    assert.notEqual(nameProblem(bad), null, JSON.stringify(bad));
  assert.match(newId(), /^[A-Za-z0-9_-]{1,32}$/);
  assert.notEqual(newId(), newId());
});

test('status is shown, and 404, 503 or bad data stay Unknown with no writes', async () => {
  const good = await setup({ get: () => reply(200, { id: 'x1', result: 'error', error: 'no_receiver',
    user_disconnected: true, priority_count: null, recent_ids: ['x0', 'x1'] }) });
  assert.equal(good.text('phoneControlAuto'), 'Paused after disconnect');
  assert.equal(good.text('phoneControlPriority'), 'Unknown');
  assert.match(good.text('phoneControlError'), /no_receiver/);
  assert.equal(good.text('phoneControlRecent'), 'x0, x1');
  for (const response of [reply(404, ''), reply(503, ''), reply(200, '<html>')]) {
    const page = await setup({ get: () => response });
    assert.equal(page.text('phoneControlAuto'), 'Unknown');
    assert.match(page.text('phoneControlMessage'), /unavailable/);
    assert.equal(page.document.getElementById('phoneResume').disabled, true);
    await page.service.run('resume_phone_connections');
    assert.equal(page.writes().length, 0);
  }
});

test('commands POST the exact JSON contract and report the receiver outcome', async () => {
  let posted = false;
  const page = await setup({
    get: () => reply(200, posted ? { ...STATUS, id: 'req-1', result: 'ok', recent_ids: ['req-1'] } : STATUS),
    write: () => { posted = true; return reply(202, { status: 'queued', id: 'req-1' }); },
  });
  await page.service.run('resume_phone_connections');
  const [url, options] = page.writes()[0];
  assert.equal(url, '/api/v1/phones/control');
  assert.equal(options.method, 'POST');
  assert.equal(options.headers['Content-Type'], 'application/json');
  assert.equal(options.credentials, 'same-origin');
  assert.deepEqual(JSON.parse(options.body), { id: 'req-1', command: 'resume_phone_connections', macs: [] });
  assert.match(page.text('phoneControlMessage'), /reports success/);
});

test('disconnect, forget and clearing the order need an unexpired second click', async () => {
  const page = await setup();
  await page.service.run('disconnect_phone');
  page.tick(11000);
  await page.service.run('disconnect_phone');
  assert.equal(page.writes().length, 0);
  await page.service.run('disconnect_phone');
  assert.equal(page.writes().length, 1);
  const input = page.document.getElementById('phoneForgetMac');
  input.value = 'nope';
  await page.service.run('forget_phone');
  assert.match(page.text('phoneControlMessage'), /AA:BB/);
  input.value = MAC;
  await page.service.run('forget_phone');
  input.value = 'AA:BB:CC:DD:EE:02';
  await page.service.run('forget_phone');
  assert.equal(page.writes().length, 1, 'an edited address needs a new confirmation');
  await page.service.run('forget_phone');
  assert.deepEqual(JSON.parse(page.writes()[1][1].body).macs, ['AA:BB:CC:DD:EE:02']);
  await page.service.run('set_phone_priority');
  assert.equal(page.writes().length, 2);
  page.document.getElementById('phonePriorityList').value = MAC;
  await page.service.run('set_phone_priority');
  assert.deepEqual(JSON.parse(page.writes()[2][1].body).macs, [MAC]);
});

test('an unconfirmed 202 is not reported as success', async () => {
  const page = await setup();
  await page.service.run('resume_phone_connections');
  assert.match(page.text('phoneControlMessage'), /not yet confirmed/);
  assert.equal(page.calls.length, 7, 'one load, one POST, five bounded polls');
});

test('refusals are explained without echoing response bodies', async () => {
  for (const [status, body, expected] of [
    [403, { error: 'disabled_by_preference' }, /allow_quick_actions/],
    [403, { error: 'forbidden' }, /denied/],
    [409, { error: 'not_persisted_in_recovery' }, /recovery mode/],
    [400, { error: 'invalid_address' }, /address is not allowed/],
    [400, { error: '<img>' }, /not accepted/],
    [503, { error: 'unavailable' }, /503/],
  ]) {
    const page = await setup({ write: () => reply(status, body) });
    await page.service.run('resume_phone_connections');
    assert.match(page.text('phoneControlMessage'), expected);
    assert.doesNotMatch(page.text('phoneControlMessage'), /<img>/);
  }
});

test('allow_quick_actions off keeps the status readable and blocks commands only', async () => {
  const prefs = { blockedMessage: () => 'Quick actions is turned off', onChange: () => {} };
  const page = await setup({ prefs, write: () => reply(200, {}) });
  assert.equal(page.text('phoneControlAuto'), 'Not paused');
  assert.equal(page.document.getElementById('phoneDisconnect').disabled, true);
  await page.service.run('resume_phone_connections');
  assert.equal(page.writes().length, 0);
  page.document.getElementById('deviceName').value = 'Kitchen';
  await page.service.saveName();
  assert.equal(page.writes().length, 1);
});

test('device name is PUT as text/plain and errors degrade cleanly', async () => {
  for (const [status, body, expected] of [
    [200, { name: 'Kitchen', applies: 'next_boot' }, /next boot/],
    [400, { error: 'invalid_name' }, /rejected/],
    [404, '', /does not support/],
    [409, { error: 'not_persisted_in_recovery' }, /recovery mode/],
    [503, '', /503/],
  ]) {
    const page = await setup({ write: () => reply(status, body) });
    page.document.getElementById('deviceName').value = 'Kitchen';
    await page.service.saveName();
    const [url, options] = page.writes()[0];
    assert.equal(url, '/api/v1/device/name');
    assert.equal(options.method, 'PUT');
    assert.match(options.headers['Content-Type'], /^text\/plain/);
    assert.equal(options.body, 'Kitchen');
    assert.match(page.text('deviceNameMessage'), expected);
  }
});

test('page wires every control and the module adds no storage or HTML sinks', () => {
  const html = readFileSync(join(__dirname, 'admin.html'), 'utf8');
  for (const id of ['phoneControlMessage', 'phoneDisconnect', 'phoneResume', 'phoneForgetMac', 'phoneForget',
    'phonePriorityList', 'phonePrioritySave', 'reloadPhoneControl', 'deviceName', 'deviceNameSave', 'deviceNameMessage'])
    assert.ok(html.includes(`id="${id}"`), id);
  const source = readFileSync(join(__dirname, 'phone-control.js'), 'utf8');
  assert.doesNotMatch(source, /innerHTML|insertAdjacentHTML|document\.write|localStorage|sessionStorage|indexedDB|cookie/);
});
