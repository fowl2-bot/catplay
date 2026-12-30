'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const html = fs.readFileSync(path.join(__dirname, 'admin.html'), 'utf8');
const css = html.split('<style>')[1]?.split('</style>')[0];

test('mobile-first CSS uses a single-column baseline and enhances at 600px', () => {
  assert.ok(css, 'CSS exists');
  const base = css.split('@media(min-width:600px)')[0];
  assert.match(base, /\.summary,\s*\.panels\s*\{[^}]*grid-template-columns:minmax\(0,1fr\)/);
  assert.match(base, /\.setting\s*\{[^}]*grid-template-columns:minmax\(0,1fr\) auto/);
  assert.match(base, /\.setting\[hidden\]\s*\{[^}]*display:none !important/);
  assert.match(base, /\.setting > \.setting-name, \.setting > \.setting-result\s*\{[^}]*grid-column:1 \/ -1/);
  assert.doesNotMatch(css, /@media\(max-width:/);
  assert.match(css, /@media\(min-width:600px\)/);
  assert.match(css, /@media\(prefers-reduced-motion:reduce\)/);
  assert.match(css, /\.metric\s*\{[^}]*minmax\(0,1fr\)/);
  assert.match(css, /safe-area-inset-bottom/);
  assert.match(css, /overflow-wrap:anywhere/);
});

test('44px minimum touch targets and no iPhone focus zoom from small input fonts', () => {
  assert.match(css, /\.section-nav a\s*\{[^}]*min-height:44px/);
  assert.match(css, /input,select\s*\{[^}]*min-height:44px/);
  assert.match(css, /input,select\s*\{[^}]*font-size:16px/);
  assert.match(css, /button\s*\{[^}]*min-height:44px/);
  assert.match(css, /:focus-visible/);
  assert.match(html, /name="viewport" content="width=device-width, initial-scale=1"/);
});

test('accessible navigation has unique IDs and correct anchor targets', () => {
  assert.match(html, /<nav class="section-nav" aria-label="Admin sections">/);
  assert.match(html, /class="skip-link" href="#status"/);
  const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map((x) => x[1]);
  assert.equal(new Set(ids).size, ids.length, 'duplicate HTML id');
  for (const href of html.matchAll(/<a\s+[^>]*href="#([^"]+)"/g)) {
    assert.ok(ids.includes(href[1]), `missing link anchor: #${href[1]}`);
  }
  for (const [before, after] of [
    ['status','usb'],['usb','audio'],['audio','wifi'],['wifi','health'],
    ['health','recovery'],['recovery','phones'],['phones','recorder'],
    ['recorder','actions'],['actions','headunit'],['headunit','firmware'],
    ['firmware','section-settings'],['section-settings','system'],
  ]) assert.ok(html.indexOf(`id="${before}"`) < html.indexOf(`id="${after}"`));
});

test('settings search is a labeled, bounded local UI not a backend query', () => {
  assert.match(html, /<label for="settingsFilter">Find a setting<\/label>/);
  assert.match(html, /id="settingsFilter" type="search"/);
  assert.match(html, /autocomplete="off"/);
  const script = fs.readFileSync(path.join(__dirname, 'admin.js'), 'utf8');
  assert.match(script, /filterInput\.addEventListener\('input', applyFilter\)/);
  assert.match(script, /form\.hidden =/);
  assert.doesNotMatch(script, /fetcher\([^\n]*filterInput/);
});
