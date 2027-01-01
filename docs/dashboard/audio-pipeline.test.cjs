'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
require('./deep-tools.js');
const pipeline=require('./audio-pipeline.js');
const stamp='2026-11-25T01:00:00Z';
const clock=Date.parse(stamp)+3000;
const sample=()=>({schema_version:1,sampled_at:stamp,sample_rate_hz:48000,channels:2,
  source_queued_ms:61,output_queued_ms:42,source_capacity_ms:171,output_capacity_ms:42,
  source_overflow_samples:0,output_overflow_samples:0,transferred_timeline_samples:4096,transfer_ready:true});
function dom() {
  const nodes=new Map();
  const node=()=>({textContent:'',children:[],className:'',attributes:{},events:new Map(),
    append(...x){this.children.push(...x);},replaceChildren(){this.children=[];},
    setAttribute(k,v){this.attributes[k]=v;},addEventListener(k,cb){this.events.set(k,cb);},
    click(){this.events.get('click')?.();}});
  return {hidden:false,createElement(){return node();},events:new Map(),
    addEventListener(k,cb){this.events.set(k,cb);},
    getElementById(k){if(!nodes.has(k))nodes.set(k,node());return nodes.get(k);}};
}
function fakeTimers() {
  let next=0, now=0;
  const tasks=new Map();
  return {
    setTimeout(cb,delay){const id=++next;tasks.set(id,{cb,at:now+delay});return id;},
    clearTimeout(id){tasks.delete(id);},
    advance(ms){
      const end=now+ms;
      for(;;){
        const nextTask=[...tasks].filter(([,task])=>task.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];
        if(!nextTask)break;
        const [id,task]=nextTask;now=task.at;tasks.delete(id);task.cb();
      }
      now=end;
    },
  };
}
const response=(value=sample())=>({ok:true,status:200,text:async()=>JSON.stringify(value)});
const flush=async()=>{await new Promise(r=>setImmediate(r));await new Promise(r=>setImmediate(r));};
test('valid measured queue shape and lower bounds render verbatim',()=>{
  assert.deepEqual(pipeline.validate(JSON.stringify(sample()),clock),sample());
  const zero=sample();zero.source_queued_ms=0;zero.output_queued_ms=0;
  assert.equal(pipeline.validate(JSON.stringify(zero),clock).source_queued_ms,0);
});
test('fail closed on impossible, stale, unknown fields or fabricated metrics',()=>{
  const mutations=[
    x=>x.schema_version=2,x=>x.secret='foo',x=>delete x.transfer_ready,
    x=>x.sample_rate_hz=0,x=>x.channels=0,x=>x.channels=100,x=>x.source_queued_ms=-1,
    x=>x.source_capacity_ms=1,x=>x.output_capacity_ms=1,
    x=>x.source_queued_ms=1e12,x=>x.source_overflow_samples=1e12,
    x=>x.transferred_timeline_samples=Number.MAX_SAFE_INTEGER,
    x=>x.transfer_ready='true',x=>x.sampled_at='yesterday',
    x=>x.sampled_at='2026-02-30T00:00:00Z',
    x=>x.sampled_at='2026-11-25T00:00:00Z',
    x=>x.sampled_at='2026-11-25T01:30:00Z',
  ];
  for(const mutate of mutations){const value=sample();mutate(value);
    assert.throws(()=>pipeline.validate(JSON.stringify(value),clock),/Invalid/);}
  assert.throws(()=>pipeline.validate('{',clock),/Invalid/);
  assert.throws(()=>pipeline.validate(JSON.stringify({...sample(),payload:'x'.repeat(4100)}),clock),/Invalid/);
});
test('two measured PCM queues show accessible occupancy bars and no audio samples',async()=>{
  const document=dom(), calls=[];
  const controller=pipeline.init(document,async(url,opts)=>{calls.push([url,opts]);return {
    ok:true,status:200,text:async()=>JSON.stringify(sample()),
  };},()=>clock,fakeTimers());
  await flush();
  assert.equal(calls.length,1);
  assert.equal(calls[0][0],'/api/v1/diagnostics/audio/pipeline');
  assert.deepEqual([calls[0][1].method,calls[0][1].cache,calls[0][1].credentials],['GET','no-store','same-origin']);
  const cards=document.getElementById('audioPipelineQueues').children;
  assert.equal(cards.length,2);
  const ingress=cards[0].children[1];
  assert.equal(ingress.attributes.role,'progressbar');
  assert.equal(ingress.attributes['aria-valuenow'],'61');
  assert.equal(ingress.attributes['aria-valuemax'],'171');
  assert.equal(ingress.children[0].attributes.style,'width:36%');
  const egress=cards[1].children[1];
  assert.equal(egress.attributes['aria-valuenow'],'42');
  assert.equal(egress.children[0].attributes.style,'width:100%');
  const metrics=document.getElementById('audioPipelineStats').children;
  assert.equal(metrics.length,5);
  assert.match(metrics[2].children[1].textContent,/0 samples/);
  assert.match(metrics[4].children[1].textContent,/4,096/);
  assert.match(document.getElementById('audioPipelineMessage').textContent,/event-driven; not speaker latency/);
  await controller.refresh();
  assert.equal(calls.length,2);
  assert.equal(cards.length,2);
});
test('unsupported route keeps prior queue details marked stale, hidden tab never requests',async()=>{
  const document=dom();let available=true,now=clock;
  const calls=[];
  const controller=pipeline.init(document,async(url)=>{calls.push(url);return available?{
    ok:true,status:200,text:async()=>JSON.stringify(sample())}:{ok:false,status:404};},()=>now,fakeTimers());
  await flush();
  assert.equal(document.getElementById('audioPipelineQueues').children.length,2);
  available=false;await controller.refresh();
  assert.equal(document.getElementById('audioPipelineQueues').children.length,2);
  assert.match(document.getElementById('audioPipelineMessage').textContent,/^Stale \(last seen.*unavailable \(404\)/);
  document.hidden=true;
  await controller.refresh();assert.equal(calls.length,2);
  document.events.get('visibilitychange')();
  assert.match(document.getElementById('audioPipelineMessage').textContent,/hidden/);
  document.hidden=false;available=true;now+=20000;
  await controller.refresh();
  assert.equal(document.getElementById('audioPipelineQueues').children.length,2,'old device sample is shown');
  assert.match(document.getElementById('audioPipelineMessage').textContent,/Stale \(last seen 23s ago\)/);
  assert.equal(calls.length,3);
});

test('source observation turns stale in visible tab without network polling; replacement cancels timer',async()=>{
  const doc=dom(),timers=fakeTimers();let now=clock,calls=0;
  const session=pipeline.init(doc,async()=>{calls++;return response({...sample(),sampled_at:new Date(now-3000).toISOString()});},()=>now,timers);
  await flush();
  const queues=doc.getElementById('audioPipelineQueues');
  assert.equal(queues.children.length,2);
  now+=5000;timers.advance(5000);
  await session.refresh();
  now+=2000;timers.advance(2000);
  assert.equal(queues.children.length,2,'old expiry canceled');
  now+=5000;timers.advance(5000);
  assert.equal(queues.children.length,2);
  assert.match(doc.getElementById('audioPipelineMessage').textContent,/Stale \(last seen 10s ago\)/);
  assert.equal(calls,2,'no extra GET to expire');
  await session.refresh();assert.equal(queues.children.length,2);
});
test('hidden-tab request invalidated even when transport ignores abort; newer response wins',async()=>{
  const doc=dom(),timers=fakeTimers(),requests=[];
  const session=pipeline.init(doc,(_url,opts)=>new Promise(resolve=>requests.push({opts,resolve})),()=>clock,timers);
  doc.hidden=true;doc.events.get('visibilitychange')();
  assert.equal(requests[0].opts.signal.aborted,true);
  doc.hidden=false;doc.events.get('visibilitychange')();
  assert.match(doc.getElementById('audioPipelineMessage').textContent,/paused/);
  assert.equal(requests.length,1);
  const latest=session.refresh();requests[1].resolve(response({...sample(),source_queued_ms:10}));await latest;
  requests[0].resolve(response());await flush();
  assert.equal(doc.getElementById('audioPipelineQueues').children[0].children[1].attributes['aria-valuenow'],'10');
});
test('timeout clears stale values and permits retry despite ignored abort',async()=>{
  const doc=dom(),timers=fakeTimers(),requests=[];
  const session=pipeline.init(doc,(_url,opts)=>new Promise(resolve=>requests.push({opts,resolve})),()=>clock,timers);
  timers.advance(4000);
  assert.equal(requests[0].opts.signal.aborted,true);
  const latest=session.refresh();requests[1].resolve(response());await latest;
  requests[0].resolve(response({...sample(),source_queued_ms:1}));await flush();
  assert.equal(doc.getElementById('audioPipelineQueues').children[0].children[1].attributes['aria-valuenow'],'61');
});

test('epoch device timestamps accept response Date and schedule expiry from it', async () => {
  const doc = dom(), timers = fakeTimers();
  const value = { ...sample(), sampled_at: '1970-01-01T00:00:00Z' };
  const reply = {
    ok: true, status: 200,
    headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:03 GMT' : null },
    text: async () => JSON.stringify(value),
  };
  pipeline.init(doc, async () => reply, () => Date.parse('2026-12-29T00:00:00Z'), timers);
  await flush();
  assert.equal(doc.getElementById('audioPipelineQueues').children.length, 2);
  assert.match(doc.getElementById('audioPipelineMessage').textContent, /event-driven; not speaker latency/);
  assert.equal(doc.getElementById('audioPipelineQueues').children[0].children[1].attributes['aria-valuenow'], '61');
});

test('optional trimmed_samples accepts old payload, validates new field, rejects other extras',()=>{
  assert.deepEqual(pipeline.validate(JSON.stringify(sample()),clock),sample());
  const withTrim={...sample(),trimmed_samples:960};
  assert.deepEqual(pipeline.validate(JSON.stringify(withTrim),clock),withTrim);
  assert.equal(pipeline.validate(JSON.stringify({...sample(),trimmed_samples:0}),clock).trimmed_samples,0);
  for(const bad of [-1,1.5,'1',null,Number.MAX_SAFE_INTEGER,2**60]){
    assert.throws(()=>pipeline.validate(JSON.stringify({...sample(),trimmed_samples:bad}),clock),/Invalid/);}
  assert.throws(()=>pipeline.validate(JSON.stringify({...withTrim,extra:1}),clock),/Invalid/);
});
test('Audio Cockpit shows trimmed samples only when reported',async()=>{
  for(const [value,expected] of [[sample(),false],[{...sample(),trimmed_samples:1920},true]]){
    const doc=dom();const timers=fakeTimers();
    global.CatPlayDeepTools={readBounded:r=>r.text()};
    pipeline.init(doc,async()=>response(value),()=>clock,timers);await flush();
    const labels=doc.getElementById('audioPipelineStats').children.map(c=>c.children[0].textContent);
    assert.equal(labels.includes('Music samples trimmed'),expected);
  }
});
