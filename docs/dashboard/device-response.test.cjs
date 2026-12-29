'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { responseNow, requireFresh, expiry } = require('./device-response.js');

test('response Date is the freshness reference for an unsynced device clock', () => {
  const browserNow = Date.parse('2026-12-29T12:00:00Z');
  const epochHeader = 'Thu, 01 Jan 1970 00:00:30 GMT';
  const response = { headers: { get: (name) => name === 'date' ? epochHeader : null } };
  const deviceNow = responseNow(response, () => browserNow);
  assert.equal(deviceNow, 30_000);
  assert.doesNotThrow(() => requireFresh(30_000, deviceNow));
  assert.doesNotThrow(() => requireFresh(0, deviceNow, 30_000));
  assert.throws(() => requireFresh(0, deviceNow + 1, 30_000), /Invalid observation timestamp/);
  assert.throws(() => requireFresh(0, deviceNow + 61_000, 60_000), /Invalid observation timestamp/);
});

test('missing, invalid or strict mock headers fall back to the injected clock', () => {
  const browserNow = Date.parse('2026-12-29T12:00:00Z');
  assert.equal(responseNow({}, () => browserNow), browserNow);
  assert.equal(responseNow({ headers: { get: () => 'not a date' } }, () => browserNow), browserNow);
  assert.equal(responseNow({ headers: { get: () => { throw Error('strict mock'); } } }, () => browserNow), browserNow);
});

test('expiry schedule uses the supplied device reference time', () => {
  const scheduled = [];
  const timers = {
    setTimeout(callback, delay) { scheduled.push(delay); return scheduled.length; },
    clearTimeout() {},
  };
  const exp = expiry(() => 0, timers);
  exp.schedule(30_000, () => {}, 60_000, 35_000);
  exp.schedule(30_000, () => {}, 60_000, 95_000);
  assert.deepEqual(scheduled, [55_000, 0]);
});
