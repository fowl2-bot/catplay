'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
require('./overview.js');
const { createHistory } = require('./activity.js');
const sample = () => JSON.parse(fs.readFileSync(path.join(__dirname,'sample-status-v1.json'),'utf8'));
function document() {
  const els = new Map();
  const element = () => ({ children: [], textContent: '', append(...nodes){ this.children.push(...nodes); }, replaceChildren(){ this.children=[]; } });
  return { createElement: element, getElementById(id){ if(!els.has(id)) els.set(id,element());return els.get(id); } };
}
test('history records only stage changes, keeps unknown explicit, and is bounded', () => {
  const doc = document();
  let clock = 0;
  const update = createHistory(doc, () => Date.parse('2026-11-23T00:00:00Z') + (clock++) * 60000);
  const d = sample();
  update(d);
  update(d);
  assert.equal(doc.getElementById('activityList').children.length, 1);
  d.links.car_usb = 'unknown';
  update(d);
  assert.match(doc.getElementById('activityList').children[0].children[1].textContent, /USB: Connected → Unknown/);
  update(null);
  assert.match(doc.getElementById('activityList').children[0].children[1].textContent, /feed unavailable/);
  update(d);
  assert.match(doc.getElementById('activityList').children[0].children[1].textContent, /feed restored/);
  for (let i=0;i<30;i++) {
    d.links.car_usb = i % 2 ? 'connected' : 'unknown';
    update(d);
  }
  assert.equal(doc.getElementById('activityList').children.length, 12);
  assert.equal(doc.getElementById('activityCount').textContent, '12 events');
});
