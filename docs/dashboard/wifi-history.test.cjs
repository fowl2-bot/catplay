'use strict';
const test=require('node:test');const assert=require('node:assert/strict');
const {createHistory,MAX}=require('./wifi-history.js');
function doc() {
  const nodes=new Map();
  const node=()=>({textContent:'',className:'',attributes:{},children:[],value:null,events:new Map(),
    addEventListener(k,fn){this.events.set(k,fn);},click(){this.events.get('click')?.();},
    append(...v){this.children.push(...v);},replaceChildren(){this.children=[];},setAttribute(k,v){this.attributes[k]=v;}});
  return {hidden:false,createElement:node,getElementById(id){if(!nodes.has(id))nodes.set(id,node());return nodes.get(id);}};
}
test('client history is bounded, deduplicated and preserves unknown counts',()=>{
  const document=doc(), jobs=new Map(); let n=0;
  const timers={setInterval(fn,ms){assert.equal(ms,15000);jobs.set(++n,fn);return n;},clearInterval(id){jobs.delete(id);}};
  const session=createHistory(document,timers);
  assert.equal(session.samples.length,0);
  assert.equal(document.getElementById('wifiClientsChart').children[0].textContent,'No measured samples');
  function add(index, count, options={}){session.record({sampled_at:new Date(Date.parse('2026-11-24T00:00:00Z')+index*15000).toISOString(),
    client_count:count,mode:'ap',channel:36,frequency_mhz:5180,...options});}
  add(0,1);assert.equal(session.samples.length,0,'no recording before explicit capture');
  document.getElementById('wifiCaptureToggle').click();
  add(0,1);add(0,2);
  assert.equal(session.samples.length,1,'same timestamp cannot duplicate');
  add(1,2);assert.equal(session.samples.at(-1).clients,2);
  add(2,null);assert.equal(session.samples.at(-1).clients,null);
  assert.equal(session.samples.at(-1).note,'Observed client count');
  add(3,0);assert.equal(session.samples.at(-1).clients,0);
  add(7,1);assert.equal(session.samples.at(-1).note,'Sampling gap >45s');
  add(8,1,{channel:44});assert.equal(session.samples.at(-1).note,'Radio state or configuration changed');
  assert.ok(document.getElementById('wifiClientsChart').attributes['aria-label'].includes('measured'));
  for(let i=9;i<55;i++)add(i,i%5,{channel:44});
  assert.equal(session.samples.length,MAX);
  document.getElementById('wifiCaptureClear').click();
  assert.equal(session.samples.length,0);
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(jobs.size,0);
  add(56,2);assert.equal(session.samples.length,0,'manual refresh while stopped must not record');
  document.getElementById('wifiCaptureToggle').click();
  add(57,2);assert.equal(session.samples.at(-1).note,'New observation baseline');
});
test('capture is user-initiated, hidden tab suppresses GETs, failed source stops timer',()=>{
  const document=doc(), jobs=new Map();let n=0;const seen=[];
  document.getElementById('reloadWifi').events.set('click',()=>seen.push('GET'));
  const timers={setInterval(fn,ms){assert.equal(ms,15000);jobs.set(++n,fn);return n;},clearInterval(id){jobs.delete(id);}};
  const session=createHistory(document,timers);
  assert.equal(jobs.size,0);
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(jobs.size,1);
  assert.deepEqual(seen,['GET']);
  jobs.values().next().value();assert.equal(seen.length,2);
  document.hidden=true;jobs.values().next().value();assert.equal(seen.length,2);
  document.hidden=false;
  session.unavailable();assert.equal(jobs.size,0);
  assert.match(document.getElementById('wifiCaptureMessage').textContent,/stopped/);
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(jobs.size,1);
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(jobs.size,0);
});
test('accessible client sample ledger exposes bounded measured UTC values',()=>{
  const document=doc();let tick=0;
  const timers={setInterval(){return ++tick;},clearInterval(){}};
  const session=createHistory(document,timers);
  const rowBody=document.getElementById('wifiSampleRows');
  assert.equal(rowBody.children.length,1);
  assert.match(rowBody.children[0].children[0].textContent,/No observed samples/);
  const add=(i,clients,extras={})=>session.record({
    sampled_at:new Date(Date.parse('2026-11-24T05:00:00Z')+i*15000).toISOString(),
    client_count:clients,mode:'ap',channel:36,frequency_mhz:5180,...extras,
  });
  add(0,1);assert.equal(session.samples.length,0,'manual source refresh is not history');
  document.getElementById('wifiCaptureToggle').click();
  add(0,1);add(1,null);add(2,3);add(3,4,{channel:44});
  assert.equal(rowBody.children.length,4);
  const cols=rowBody.children.map((x)=>x.children.map((td)=>td.textContent));
  assert.deepEqual(cols[0],['05:00:45Z','4','Radio state or configuration changed']);
  assert.equal(cols[1][2],'Observed client count');
  assert.equal(cols[2][1],'Unknown');
  assert.equal(cols[3][2],'New observation baseline');
  assert.match(document.getElementById('wifiSampleCount').textContent,/4 measured samples/);
  assert.ok(cols.every((row)=>row.length===3));
  for(let i=4;i<52;i++)add(i,i%5,{channel:44});
  assert.equal(rowBody.children.length,MAX,'bounded chart and accessible table share limit');
  assert.equal(session.samples.length,MAX);
  document.getElementById('wifiCaptureToggle').click();
  const before=rowBody.children.length;
  add(53,1);
  assert.equal(rowBody.children.length,before);
  document.getElementById('wifiCaptureClear').click();
  assert.equal(rowBody.children.length,1);
  assert.match(document.getElementById('wifiSampleCount').textContent,/0 measured samples/);
});

test('dashboard pause also stops an opt-in Wi-Fi capture tick without fetching',()=>{
  const document=doc(), jobs=new Map(); let n=0;
  const timers={setInterval(fn){jobs.set(++n,fn);return n;},clearInterval(id){jobs.delete(id);}};
  const session=createHistory(document,timers);
  let clicks=0;
  document.getElementById('reloadWifi').events.set('click',()=>{clicks++;});
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(clicks,1);
  globalThis.CatPlayPrefs={isPaused:()=>true};
  try { for (const fn of jobs.values()) fn(); } finally { delete globalThis.CatPlayPrefs; }
  assert.equal(clicks,1,'no fetch while paused');
  for (const fn of jobs.values()) fn();
  assert.equal(clicks,2,'resumes when not paused');
  session.stop();
});
