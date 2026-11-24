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
test('radio history bounded, deduplicated, counter reset does not become negative or spurious zero',()=>{
  const document=doc(), jobs=new Map(); let n=0;
  const timers={setInterval(fn,ms){assert.equal(ms,15000);jobs.set(++n,fn);return n;},clearInterval(id){jobs.delete(id);}};
  const session=createHistory(document,timers);
  assert.equal(session.samples.length,0);
  assert.equal(document.getElementById('wifiClientsChart').children[0].textContent,'No measured samples');
  function add(index, count, retry, options={}){session.record({sampled_at:new Date(Date.parse('2026-11-24T00:00:00Z')+index*15000).toISOString(),
    client_count:count,tx_retries:retry,mode:'ap',channel:36,frequency_mhz:5180,...options});}
  add(0,1,5);assert.equal(session.samples.length,0,'no recording before explicit capture');
  document.getElementById('wifiCaptureToggle').click();
  add(0,1,5);add(0,1,99);
  assert.equal(session.samples.length,1,'same timestamp cannot duplicate');
  add(1,2,9);assert.equal(session.samples.at(-1).retryDelta,4);
  add(2,3,1);assert.equal(session.samples.at(-1).retryDelta,null,'driver/boot counter reset not a negative delta');
  assert.equal(session.samples.at(-1).reset,true);
  add(3,null,null);assert.equal(session.samples.at(-1).retryDelta,null);
  add(4,0,2);assert.equal(session.samples.at(-1).retryDelta,null);
  add(5,2,6);assert.equal(session.samples.at(-1).retryDelta,4);
  add(6,1,9,{channel:44});
  assert.equal(session.samples.at(-1).retryDelta,null,'radio configuration change invalidates comparison');
  assert.equal(session.samples.at(-1).gap,true);
  add(7,1,13,{channel:44});assert.equal(session.samples.at(-1).retryDelta,4);
  add(11,1,25,{channel:44});
  assert.equal(session.samples.at(-1).retryDelta,null,'long sampling gap invalidates comparison');
  assert.equal(session.samples.at(-1).gap,true);
  assert.ok(document.getElementById('wifiClientsChart').attributes['aria-label'].includes('measured'));
  for(let i=12;i<55;i++)add(i,i%5,i+100,{channel:44});
  assert.equal(session.samples.length,MAX);
  document.getElementById('wifiCaptureClear').click();
  assert.equal(session.samples.length,0);
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(jobs.size,0);
  add(56,2,50);assert.equal(session.samples.length,0,'manual refresh while stopped must not record');
  document.getElementById('wifiCaptureToggle').click();
  add(57,2,60);assert.equal(session.samples.at(-1).retryDelta,null,'resuming capture cannot bridge stopped interval');
  document.getElementById('wifiCaptureToggle').click();
  assert.equal(document.getElementById('wifiRetriesChart').children[0].textContent,'No measured samples');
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
