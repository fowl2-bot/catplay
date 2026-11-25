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
  for (let i=0;i<160;i++) {
    d.links.car_usb = i % 2 ? 'connected' : 'unknown';
    update(d);
  }
  assert.equal(doc.getElementById('activityList').children.length, 128);
  assert.equal(doc.getElementById('activityCount').textContent, '128 events');
});

test('flight recorder filters feed vs connection changes and explicitly exports CSV', () => {
  const nodes = new Map();
  const element = () => ({ children: [], textContent:'',value:'all', disabled:false,
    events:new Map(),addEventListener(name,fn){this.events.set(name,fn);},
    append(...n){this.children.push(...n);},replaceChildren(){this.children=[];} });
  const doc = {createElement:element,getElementById(id){if(!nodes.has(id))nodes.set(id,element());return nodes.get(id);}};
  const downloads=[];
  const update = createHistory(doc, () => Date.parse('2026-11-23T00:00:00Z'),(content)=>downloads.push(content));
  const d=sample();update(d);d.links.wifi='unknown';update(d); // Wi-Fi not in stages; no event
  d.links.car_usb='unknown';update(d);update(null);
  const selector=doc.getElementById('activityFilter');
  selector.value='feed';selector.events.get('change')();
  assert.equal(doc.getElementById('activityList').children.length,2);
  doc.getElementById('activityExport').events.get('click')();
  assert.equal(downloads.length,1);
  assert.match(downloads[0],/Status feed unavailable/);
  assert.doesNotMatch(downloads[0],/USB:/);
  doc.getElementById('activityClear').events.get('click')();
  assert.equal(doc.getElementById('activityList').children.length,0);
  assert.equal(doc.getElementById('activityExport').disabled,true);
});
test('exported CSV protects spreadsheet formula beginnings',()=>{
  const {csv}=require('./activity.js');
  const content=csv([{time:'2026-11-23T00:00:00Z',type:'connection',text:'=1+1'}]);
  assert.match(content,/"'=1\+1"/);
  assert.match(content,/Time,Type,Observation\r\n/);
});
