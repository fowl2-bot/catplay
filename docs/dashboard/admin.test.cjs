'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { validateProps, checkValue, endpoint, renderProps, init } = require('./admin.js');
const status = require('./viewer.js');
const settings = [
  { name: 'boot_enable', type: 'bool', value: 'true' },
  { name: 'video_fps', type: 'int', value: '30', min: 1, max: 60 },
  { name: 'theme', type: 'enum', value: 'dark', values: ['dark', 'light'] },
  { name: 'public_name', type: 'string', value: 'CatPlay', min_len: 1, max_len: 32 },
];
const props = () => structuredClone(settings);
class Element {
  constructor(tag = 'div') {
    this.tagName = tag;
    this.children = [];
    this.textContent = '';
    this.value = '';
    this.disabled = false;
    this.hidden = true;
    this.events = new Map();
    this.attributes = {};
  }
  append(...children) { this.children.push(...children); }
  replaceChildren() { this.children = []; }
  setAttribute(name, value) { this.attributes[name] = value; }
  addEventListener(name, cb) { this.events.set(name, cb); }
  set innerHTML(_) { throw Error('Unsafe HTML assignment'); }
}
function document() {
  const els = new Map();
  return {
    createElement: (name) => new Element(name),
    getElementById: (id) => {
      if (!els.has(id)) els.set(id, new Element());
      return els.get(id);
    },
  };
}
const response = (body, ok = true) => ({ ok, text: async () => body });
const flush = () => new Promise((resolve) => setImmediate(resolve));

test('upstream prop JSON typed forms validate and preserve canonical values', () => {
  assert.deepEqual(validateProps(JSON.stringify(settings)), settings);
  assert.equal(checkValue(settings[0], '1'), 'true');
  assert.equal(checkValue(settings[0], '0'), 'false');
  assert.equal(checkValue(settings[1], '030'), '30');
  assert.equal(checkValue(settings[2], 'light'), 'light');
  assert.equal(checkValue(settings[3], 'CarPlay UI'), 'CarPlay UI');
  const unicode = { ...settings[3], max_len: 3 };
  assert.throws(() => checkValue(unicode, 'éé'), /Invalid/); // Rust limits UTF-8 bytes, not JS characters
  assert.equal(endpoint('g_iphone_start_delay'), '/prop/g_iphone_start_delay');
});

test('bounds and name validation reject arbitrary, duplicated or secret-bearing fields', () => {
  const corruptions = [
    (xs) => { xs[0].name = '../cgi-bin/reboot.cgi'; },
    (xs) => { xs[0].name = 123; },
    (xs) => { xs[0].name = '<script>secret</script>'; },
    (xs) => { xs[1].name = xs[0].name; },
    (xs) => { xs[0].secret = 'DO_NOT_RENDER'; },
    (xs) => { xs[0].value = 'now'; },
    (xs) => { xs[1].max = 200000000000; },
    (xs) => { xs[1].value = '62'; },
    (xs) => { xs[2].values.push('dark'); },
    (xs) => { xs[2].value = 'neon'; },
    (xs) => { xs[3].max_len = 30000; },
    (xs) => { xs[3].value = 'hi\nnext'; },
  ];
  for (const corrupt of corruptions) {
    const current = props(); corrupt(current);
    assert.throws(() => validateProps(JSON.stringify(current)), /Invalid/);
  }
  assert.throws(() => validateProps(JSON.stringify(props()).repeat(1000)), /Invalid/);
  assert.throws(() => validateProps(JSON.stringify(Array(65).fill(settings[0]))), /Invalid/);
  for (const invalid of [{}, null, '<img src=x>', 'broken']) {
    assert.throws(() => validateProps(JSON.stringify(invalid)), /Invalid/);
  }
  assert.deepEqual(validateProps('[]'), []);
  assert.throws(() => endpoint('x/../reboot'), /Invalid/);
});

test('value validation rejects invalid writes before any request', () => {
  for (const [prop, values] of [
    [settings[0], ['yes', '2', '', 'true\nfalse']],
    [settings[1], ['61', '0', '-1', '1.5', '1e1', 'NaN', ' 10', '2147483648']],
    [settings[2], ['neon', '<img>', 'light\r']],
    [settings[3], ['', 'x'.repeat(33), 'two\tlines']],
  ]) for (const value of values) assert.throws(() => checkValue(prop, value), /Invalid/);
});

test('settings DOM is safe; no request happens before explicit Save', async () => {
  const doc = document();
  const saves = [];
  renderProps(props(), doc, async (p, v) => { saves.push([p.name, v]); return v; });
  const forms = doc.getElementById('settings').children;
  assert.equal(forms.length, 4);
  assert.equal(forms[1].children[0].children[0].textContent, 'Video FPS');
  assert.equal(forms[1].children[0].children[1].textContent, 'video_fps');
  assert.equal(forms[1].children[0].tagName, 'label');
  assert.equal(forms[1].children[0].htmlFor, forms[1].children[1].id);
  assert.equal(forms[1].children[1].type, 'number');
  assert.equal(forms[2].children[1].children.length, 2);
  assert.deepEqual(saves, []);
  const form = forms[1], field = form.children[1], message = form.children[3];
  field.value = '47';
  await form.events.get('submit')({ preventDefault() {} });
  assert.deepEqual(saves, [['video_fps', '47']]);
  assert.equal(message.textContent, 'Saved');
  assert.equal(field.disabled, false);
  field.value = '999';
  await form.events.get('submit')({ preventDefault() {} });
  assert.deepEqual(saves, [['video_fps', '47']]);
  assert.equal(message.textContent, 'Invalid setting value');
});

test('failed write rolls back the last confirmed value without reflecting secret errors', async () => {
  const doc = document();
  renderProps([settings[3]], doc, async () => { throw new Error('password=secret'); });
  const form = doc.getElementById('settings').children[0];
  form.children[1].value = 'NewName';
  await form.events.get('submit')({ preventDefault() {} });
  assert.equal(form.children[1].value, 'CatPlay');
  assert.equal(form.children[3].textContent, 'Save unconfirmed; displayed value reverted. Reload to verify.');
  assert.doesNotMatch(form.children[3].textContent, /secret|password/);
});

test('live admin uses same-origin GETs and PUT; status endpoint is optional', async () => {
  const doc = document(), calls = [];
  const fixture = JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8'));
  fixture.captured_at = new Date().toISOString();
  const fake = async (url, opts) => {
    calls.push([url, opts]);
    if (url === '/props') return response(JSON.stringify(props()));
    if (url === '/api/v1/status') return response(JSON.stringify(fixture));
    if (url === '/prop/video_fps') return response(opts.body);
    return response('unknown', false);
  };
  const timers = { setInterval: () => 42, clearInterval: () => {} };
  const session = init(doc, fake, status, timers);
  await flush();
  assert.equal(doc.getElementById('settings').children.length, 4);
  assert.equal(doc.getElementById('report').hidden, false);
  assert.equal(doc.getElementById('availability').textContent, 'Available');
  assert.deepEqual(calls.map(([url]) => url), ['/props', '/api/v1/status']);
  for (const [,opts] of calls) {
    assert.equal(opts.credentials, 'same-origin');
    assert.equal(opts.redirect, 'error');
    assert.equal(opts.cache, 'no-store');
  }
  const form = doc.getElementById('settings').children[1];
  form.children[1].value = '45';
  await form.events.get('submit')({ preventDefault() {} });
  assert.equal(calls[2][0], '/prop/video_fps');
  assert.equal(calls[2][1].method, 'PUT');
  assert.equal(calls[2][1].signal instanceof AbortSignal, true);
  assert.equal(calls[2][1].body, '45');
  assert.equal(calls[2][1].headers['Content-Type'], 'text/plain; charset=utf-8');
  session.stop();
});

test('unavailable status keeps the last report marked stale; existing /props can still work', async () => {
  const doc = document();
  const fixture = JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8'));
  fixture.captured_at = new Date().toISOString();
  let works = true;
  const fake = async (url) => url === '/props' ? response('[]') : response(JSON.stringify(fixture), works);
  const session = init(doc, fake, status, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  assert.equal(doc.getElementById('report').hidden, false);
  works = false;
  await session.loadStatus();
  assert.equal(doc.getElementById('report').hidden, false);
  assert.equal(doc.getElementById('statusBadge').textContent, 'Status stale');
  assert.equal(doc.getElementById('freshness').textContent, 'Stale');
  assert.match(doc.getElementById('statusMessage').textContent, /^Stale \(last seen \d+s ago\).*unavailable/);
  assert.match(doc.getElementById('settings').children[0].textContent, /No properties/);
  session.stop();
});

test('firmware absent or invalid response never creates editable controls', async () => {
  const doc = document();
  let mode = 'invalid';
  const fake = async (url) => url === '/props' ?
    mode === 'invalid' ? response('{"secret":"x"}') : response('unauthorized', false) : response('', false);
  const session = init(doc, fake, status, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  assert.equal(doc.getElementById('settings').children.length, 0);
  assert.match(doc.getElementById('settingsMessage').textContent, /unavailable/);
  mode = 'unauthorized';
  await session.loadSettings();
  assert.equal(doc.getElementById('settings').children.length, 0);
  session.stop();
});

test('local name filtering hides nonmatches without issuing writes or discarding edits', async () => {
  const doc = document();
  const calls = [];
  const fake = async (url, options) => {
    calls.push([url, options.method]);
    return url === '/props' ? response(JSON.stringify(props())) : response('Not found', false);
  };
  const session = init(doc, fake, status, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  const filter = doc.getElementById('settingsFilter');
  const forms = doc.getElementById('settings').children;
  assert.equal(filter.disabled, false);
  forms[1].children[1].value = '44';
  filter.value = 'theme';
  filter.events.get('input')();
  assert.deepEqual(forms.map((x) => x.hidden), [true, true, false, true]);
  assert.match(doc.getElementById('settingsMessage').textContent, /1 of 4 settings match/);
  filter.value = '';
  filter.events.get('input')();
  assert.equal(forms[1].children[1].value, '44', 'unsaved edit should survive filtering');
  assert.ok(forms.every((x) => !x.hidden));
  assert.deepEqual(calls.map((c) => c[1]), ['GET', 'GET']);
  session.stop();
});

test('mobile refresh polls pause when document hidden and resume on visible page', async () => {
  const doc = document();
  let tick;
  const calls = [];
  const network = async (url) => { calls.push(url); return response('unavailable', false); };
  const session = init(doc, network, status, { setInterval: (f) => { tick = f; return 3; }, clearInterval: () => {} });
  await flush();
  const before = calls.length;
  doc.hidden = true;
  tick();
  await flush();
  assert.equal(calls.length, before);
  doc.hidden = false;
  tick();
  await flush();
  assert.equal(calls.length, before + 1);
  session.stop();
});

test('firmware 403 locks settings without exposing edit controls or retrying writes', async () => {
  const doc = document(), calls = [];
  const network = async (url, opts) => {
    calls.push([url, opts.method]);
    if (url === '/props') return { ok: false, status: 403, text: async () => 'secret-error-body' };
    return response('Not installed', false);
  };
  const session = init(doc, network, status, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  assert.deepEqual(doc.getElementById('settings').children, []);
  assert.equal(doc.getElementById('settingsFilter').disabled, true);
  assert.match(doc.getElementById('settingsMessage').textContent, /denied access to local properties/);
  assert.doesNotMatch(doc.getElementById('settingsMessage').textContent, /secret/);
  assert.ok(calls.every(([, method]) => method === 'GET'));
  session.stop();
});

test('admin HTML uses same-origin-only CSP and no remote assets or hidden write automation', () => {
  const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
  const source = fs.readFileSync(path.join(__dirname, 'admin.js'), 'utf8');
  assert.match(html, /connect-src 'self'/);
  assert.match(html, /form-action 'none'/);
  assert.match(html, /script type="module" src="\.\/spa-entry\.ts"/);
  const entry = fs.readFileSync(path.join(__dirname, 'spa-entry.ts'), 'utf8');
  for (const source of ['viewer.js', 'admin.js', 'diagnostics.js']) {
    assert.ok(entry.includes(`./${source}`));
  }
  assert.doesNotMatch(html, /https?:\/\//);
  assert.doesNotMatch(source, /\.innerHTML\s*=|\beval\s*\(/);
  assert.doesNotMatch(source, /\blocalStorage\b|\bWebSocket\b/);
  assert.match(source, /addEventListener\('submit'/);
});

test('dirty setting highlights only modified values, avoids no-op PUT, and clears on Save', async () => {
  const doc = document(), saved = [];
  renderProps(props(), doc, async (p, v) => { saved.push([p.name, v]); return v; });
  const form = doc.getElementById('settings').children[1];
  const field = form.children[1], button = form.children[2];
  await form.events.get('submit')({ preventDefault() {} });
  assert.deepEqual(saved, [], 'unchanged properties must not send writes');
  assert.equal(form.children[3].textContent, 'Already saved');
  field.value = '50';
  field.events.get('input')();
  assert.match(form.className, /is-dirty/);
  assert.equal(button.textContent, 'Save change');
  await form.events.get('submit')({ preventDefault() {} });
  assert.deepEqual(saved, [['video_fps', '50']]);
  assert.equal(form.className, 'setting');
  assert.equal(button.textContent, 'Save');
});

test('changed-only setting filter and two-step reload protect unsaved edits', async () => {
  const doc = document(), calls = [];
  const fake = async (url, options) => {
    calls.push([url, options.method]);
    return url === '/props' ? response(JSON.stringify(props())) : response('Unavailable', false);
  };
  const session = init(doc, fake, status, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  const forms = doc.getElementById('settings').children;
  const changedOnly = doc.getElementById('changedOnly');
  assert.equal(changedOnly.disabled, false);
  assert.match(doc.getElementById('settingsDirtyCount').textContent, /No unsaved/);
  forms[1].children[1].value = '50';
  forms[1].children[1].events.get('input')();
  assert.match(doc.getElementById('settingsDirtyCount').textContent, /1 unsaved/);
  changedOnly.checked = true;
  changedOnly.events.get('change')();
  assert.deepEqual(forms.map((form) => form.hidden), [true, false, true, true]);
  doc.getElementById('reloadSettings').events.get('click')();
  await flush();
  assert.match(doc.getElementById('settingsMessage').textContent, /Select Reload settings again/);
  assert.equal(calls.filter(([path]) => path === '/props').length, 1);
  assert.equal(forms[1].children[1].value, '50', 'first Reload must preserve unsaved value');
  doc.getElementById('reloadSettings').events.get('click')();
  await flush();
  assert.equal(calls.filter(([path]) => path === '/props').length, 2);
  assert.equal(doc.getElementById('settings').children[1].children[1].value, '30');
  assert.match(doc.getElementById('settingsDirtyCount').textContent, /No unsaved/);
  assert.ok(calls.every(([, method]) => method === 'GET'), 'filter and reload cannot write');
  session.stop();
});

test('changes only follows saved non-defaults and unsaved edits across save, failed PUT, reset, reload and search', async () => {
  const doc = document();
  let failPut = false;
  const data = [
    { name: 'video_fps', type: 'int', value: '45', default: '30', min: 1, max: 60 },
    { name: 'boot_enable', type: 'bool', value: 'true' }, // no default reported: never guessed
    { name: 'theme', type: 'enum', value: 'dark', default: 'dark', values: ['dark', 'light'] },
  ];
  const fake = async (url, options) => {
    if (url === '/props') return response(JSON.stringify(data));
    if (options.method === 'PUT') return failPut ? response('x', false) : response(options.body);
    return response('Unavailable', false);
  };
  const session = init(doc, fake, status, { setInterval: () => 1, clearInterval: () => {} });
  await flush();
  const forms = doc.getElementById('settings').children;
  const changedOnly = doc.getElementById('changedOnly');
  const filter = doc.getElementById('settingsFilter');
  const summary = () => doc.getElementById('settingsDirtyCount').textContent;
  const hidden = () => forms.map((f) => f.hidden);
  const toggle = (on) => { changedOnly.checked = on; changedOnly.events.get('change')(); };
  assert.match(summary(), /No unsaved changes; 1 saved value differs/);
  toggle(true);
  assert.deepEqual(hidden(), [false, true, true], 'saved non-default only');
  assert.match(doc.getElementById('settingsMessage').textContent, /1 of 3 settings match \(1 changed setting in total\)/);
  // Search composes with the filter and shows an empty state.
  filter.value = 'theme'; filter.events.get('input')();
  assert.deepEqual(hidden(), [true, true, true]);
  assert.equal(doc.getElementById('settingsEmpty').hidden, false);
  assert.match(doc.getElementById('settingsEmpty').textContent, /No changed settings match this search/);
  filter.value = ''; filter.events.get('input')();
  assert.equal(doc.getElementById('settingsEmpty').hidden, true);
  // Unsaved edit on a settings without a default appears, and reverting hides it.
  const bootField = forms[1].children[1];
  bootField.value = 'false'; bootField.events.get('input')();
  assert.deepEqual(hidden(), [false, false, true]);
  assert.match(summary(), /1 unsaved change; 1 saved value differs/);
  bootField.value = 'true'; bootField.events.get('input')();
  assert.deepEqual(hidden(), [false, true, true]);
  // Use default (reset) leaves an unsaved edit until saved.
  const fpsForm = forms[0];
  const restore = fpsForm.children.find((c) => c.className === 'ghost setting-restore');
  restore.events.get('click')();
  assert.match(summary(), /1 unsaved change; 0 saved values differ/);
  assert.equal(fpsForm.hidden, false);
  await fpsForm.events.get('submit')({ preventDefault() {} });
  assert.deepEqual(hidden(), [true, true, true], 'saved back to default');
  assert.equal(doc.getElementById('settingsEmpty').hidden, false);
  assert.match(doc.getElementById('settingsEmpty').textContent, /No settings have unsaved edits/);
  // Failed PUT keeps the edit out: value reverts and the row follows the saved value.
  failPut = true;
  const themeField = forms[2].children[1];
  themeField.value = 'light'; themeField.events.get('input')();
  assert.equal(forms[2].hidden, false);
  await forms[2].events.get('submit')({ preventDefault() {} });
  assert.equal(themeField.value, 'dark');
  assert.equal(forms[2].hidden, true, 'failed save leaves nothing changed');
  // Successful save of a non-default value shows it; reload re-evaluates from the device.
  failPut = false;
  themeField.value = 'light'; themeField.events.get('input')();
  await forms[2].events.get('submit')({ preventDefault() {} });
  assert.equal(forms[2].hidden, false);
  assert.match(summary(), /No unsaved changes; 1 saved value differs/);
  data[2].value = 'dark'; data[0].value = '30';
  doc.getElementById('reloadSettings').events.get('click')();
  await flush();
  assert.match(summary(), /No unsaved changes; 0 saved values differ/);
  assert.deepEqual(doc.getElementById('settings').children.map((f) => f.hidden), [true, true, true]);
  session.stop();
});

test('single ssh_enabled property saves the canonical value and surfaces recovery conflict', async () => {
  const doc = document(), calls = [];
  let enabled = 'true', recovery = false;
  const transport = async (url, options) => {
    calls.push([url, options.method, options.body]);
    if (url === '/props') return response(JSON.stringify([{name: 'ssh_enabled', type: 'bool', value: enabled}]));
    if (url === '/prop/ssh_enabled') {
      if (recovery) return {ok:false, status:409, text:async () => assert.fail('Error body must not be read')};
      enabled = options.body;
      return response(enabled);
    }
    return {ok:false, status:503};
  };
  const session = init(doc, transport, status, { setInterval: () => 1, clearInterval() {} });
  await flush();
  assert.equal(doc.getElementById('settingsMessage').textContent, '1 setting available');
  assert.match(doc.getElementById('statusMessage').textContent, /503.*no current status snapshot/);
  const kids = doc.getElementById('settings').children;
  assert.equal(kids[0].className, 'group-head', 'a catalog-known key gets a group heading');
  const form = kids.find((c) => c.events?.has?.('submit'));
  const [label, field, , result] = form.children;
  assert.equal(label.children[0].textContent, 'SSH access');
  assert.equal(label.children[1].textContent, 'ssh_enabled', 'raw name stays visible');
  assert.equal(field.value, 'true');
  field.value = 'false';
  await form.events.get('submit')({ preventDefault() {} });
  assert.equal(field.value, 'false');
  assert.equal(result.textContent, 'Saved');
  recovery = true;
  field.value = 'true';
  await form.events.get('submit')({ preventDefault() {} });
  assert.equal(field.value, 'false');
  assert.match(result.textContent, /Recovery mode cannot persist/);
  assert.deepEqual(calls.filter(([, method]) => method === 'PUT'), [
    ['/prop/ssh_enabled', 'PUT', 'false'], ['/prop/ssh_enabled', 'PUT', 'true'],
  ]);
  session.stop();
});

test('status freshness uses response Date when the device clock is epoch', async () => {
  const doc = document();
  const fixture = JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8'));
  fixture.captured_at = '1970-01-01T00:00:30Z';
  const network = async (url) => {
    if (url === '/props') return response(JSON.stringify(props()));
    if (url === '/api/v1/status') return {
      ok: true,
      headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:30 GMT' : null },
      text: async () => JSON.stringify(fixture),
    };
    return response('unknown', false);
  };
  const session = init(doc, network, status, { setInterval: () => 1, clearInterval() {} });
  await flush();
  assert.equal(doc.getElementById('statusMessage').textContent, 'Connected to status service');
  assert.equal(doc.getElementById('freshness').textContent, 'Fresh');
  assert.equal(doc.getElementById('age').textContent, '0s since capture');
  session.stop();
});

function expiryHarness(ageMs = 0) {
  const doc = document();
  const listeners = new Map();
  doc.addEventListener = (name, cb) => listeners.set(name, cb);
  const fixture = JSON.parse(fs.readFileSync(path.join(__dirname, 'sample-status-v1.json'), 'utf8'));
  const base = Date.parse('2026-12-31T00:00:00Z');
  const state = { now: base, statusOk: true, calls: 0, captured: base - ageMs, jobs: new Map(), n: 0 };
  const network = async (url) => {
    if (url === '/props') return response(JSON.stringify(props()));
    if (url !== '/api/v1/status') return response('unknown', false);
    state.calls++;
    if (!state.statusOk) return response('down', false);
    const body = { ...fixture, captured_at: new Date(state.captured).toISOString() };
    return { ok: true, text: async () => JSON.stringify(body), headers: { get: () => new Date(state.now).toUTCString() } };
  };
  const clocks = {
    now: () => state.now,
    setInterval: () => 1, clearInterval() {},
    setTimeout(fn, ms) { const id = ++state.n; state.jobs.set(id, { fn, at: state.now + ms }); return id; },
    clearTimeout(id) { state.jobs.delete(id); },
  };
  return { doc, listeners, state, session: init(doc, network, status, clocks) };
}
const advance = (state, ms) => { state.now += ms; for (const [id, job] of state.jobs) if (job.at <= state.now) { state.jobs.delete(id); job.fn(); } };

test('report turns stale on a device-relative timer without any further poll', async () => {
  const { doc, state, session } = expiryHarness();
  await flush();
  assert.equal(doc.getElementById('report').hidden, false);
  const calls = state.calls;
  advance(state, 59000);
  assert.equal(doc.getElementById('report').hidden, false, 'still fresh before the limit');
  advance(state, 1500);
  assert.equal(doc.getElementById('report').hidden, false, 'last report is kept');
  assert.equal(doc.getElementById('statusBadge').textContent, 'Status stale');
  assert.match(doc.getElementById('statusMessage').textContent, /Stale \(last seen 60s ago\)/);
  advance(state, 120000);
  assert.match(doc.getElementById('statusMessage').textContent, /Stale \(last seen [23]m ago\)/, 'age label advances');
  assert.equal(state.calls, calls, 'expiry itself makes no request');
  session.stop();
});

test('expiry counts from the device capture time, not from receipt', async () => {
  const { doc, state, session } = expiryHarness(50000); // already 50 s old on arrival
  await flush();
  assert.equal(doc.getElementById('report').hidden, false);
  advance(state, 9000);
  assert.equal(doc.getElementById('report').hidden, false);
  advance(state, 1100);
  assert.equal(doc.getElementById('statusBadge').textContent, 'Status stale');
  session.stop();
});

test('a newer report supersedes the old timer and a failure marks it stale at once', async () => {
  const { doc, state, session } = expiryHarness();
  await flush();
  advance(state, 40000);
  state.captured = state.now;
  await session.loadStatus();
  assert.equal(state.jobs.size, 1, 'one live expiry timer');
  advance(state, 30000); // past the first deadline, inside the second
  assert.equal(doc.getElementById('report').hidden, false);
  state.statusOk = false;
  await session.loadStatus();
  assert.equal(doc.getElementById('report').hidden, false);
  assert.equal(state.jobs.size, 1, 'only the age-label timer remains');
  assert.equal(doc.getElementById('statusBadge').textContent, 'Status stale');
  session.stop();
});

test('returning to a visible tab marks an overdue report even if the timer was throttled', async () => {
  const { doc, listeners, state, session } = expiryHarness();
  await flush();
  doc.hidden = true;
  state.jobs.clear(); // a throttled hidden tab never ran its timer
  state.now += 120000;
  state.statusOk = false;
  doc.hidden = false;
  const calls = state.calls;
  listeners.get('visibilitychange')();
  assert.match(doc.getElementById('statusMessage').textContent, /Stale \(last seen 2m ago\)/, 'overdue report marked immediately');
  await flush();
  assert.equal(state.calls, calls + 1, 'refresh is attempted when not paused');
  session.stop();
});
