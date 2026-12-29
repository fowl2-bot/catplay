'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const deep = require('./deep-tools.js');
// Keep existing tests independent of real expiry timers.
const init=(doc,transport,clock,timers={setTimeout(cb,ms){const id=setTimeout(()=>cb(),ms);id.unref();return id;},clearTimeout})=>deep.init(doc,transport,clock,timers);
const stamp = '2026-11-24T06:30:00Z';
const clock = Date.parse(stamp) + 3000;
const base = () => ({schema_version:1,sampled_at:stamp});
const usb = () => ({...base(),role:'device',enumeration:'configured',speed:'high',vbus_present:true,
  advertised_ma:500,resets:2,disconnects:1,protocol_errors:0,last_failure:'none'});
const audio = () => ({...base(),stream:'active',output_route:'headunit',input_route:'phone',sample_rate_hz:48000,
  channels:2,buffer_ms:40,underruns:3,overruns:0,ducking:'inactive'});
const health = () => ({...base(),uptime_seconds:500,soc_temp_mc:52800,service_restarts:1,
  last_boot_reason:'power_on',watchdog:'armed',brownouts:null});
const recovery = () => ({...base(),boot_medium:'nand',active_slot:'a',fallback_slot:'b',
  image_integrity:'unknown',recovery_tested:'not_tested',fallback_available:null,last_boot:'normal'});
const phones = () => ({...base(),session:'connected',slots:[
  {slot:1,state:'connected',priority:1,can_select:false},
  {slot:2,state:'paired',priority:2,can_select:true},
]});
const serializers = [
  ['USB',deep.validateUsb,usb],['Audio',deep.validateAudio,audio],
  ['Health',deep.validateHealth,health],['Recovery',deep.validateRecovery,recovery],
  ['Phones',deep.validatePhones,phones],
];
for (const [name,fn,fixture] of serializers) {
  test(`${String(name)}: validates exact known DTO, nullability, source timestamp and size cap`,()=>{
    assert.deepEqual(fn(JSON.stringify(fixture())),fixture());
    for(const mutate of [
      x=>x.schema_version=2, x=>x.password='UNTRUSTED', x=>delete x.sampled_at,
      x=>x.sampled_at='2026-02-30T00:00:00Z', x=>x.sampled_at='yesterday',
    ]) {
      const item=fixture();mutate(item);assert.throws(()=>fn(JSON.stringify(item)),/Invalid/);
    }
    assert.throws(()=>fn(JSON.stringify({...fixture(),secret:'x'.repeat(4300)})),/Invalid/);
    assert.throws(()=>fn('{"schema_version":'),/Invalid/);
  });
}
test('USB: numerical limits and enum mismatches never become plausible telemetry',()=>{
  for(const mutate of [d=>d.role='server',d=>d.speed='4.0',d=>d.resets=-1,d=>d.advertised_ma=9999,
    d=>d.vbus_present='no',d=>d.protocol_errors=1e22,d=>d.last_failure='/etc/passwd']){
    const d=usb();mutate(d);assert.throws(()=>deep.validateUsb(JSON.stringify(d)),/Invalid/);
  }
  const none=usb();none.advertised_ma=null;none.vbus_present=null;none.resets=null;
  assert.equal(deep.validateUsb(JSON.stringify(none)).resets,null);
  assert.match(deep.rows('usb',none).find(([label])=>label==='USB resets')[1],/Unknown/);
});
test('Audio: no raw audio or mic payload; null means unknown rather than silent',()=>{
  for(const mutate of [d=>d.sample_rate_hz=441.1,d=>d.channels=0,d=>d.stream='recording',
    d=>d.mic_samples=[1,2,3],d=>d.input_route='actual phone name',d=>d.underruns=-5]){
    const d=audio();mutate(d);assert.throws(()=>deep.validateAudio(JSON.stringify(d)),/Invalid/);
  }
  const d=audio();d.buffer_ms=null;assert.equal(deep.rows('audio',d).find(x=>x[0]==='Buffer target')[1],'Unknown');
});
test('Health: genuine signed millidegrees and observed reboot causes only',()=>{
  const d=health();d.soc_temp_mc=-10500;
  assert.equal(deep.rows('health',deep.validateHealth(JSON.stringify(d))).find(x=>x[0]==='SoC temperature')[1],'-10.5 °C');
  for(const mutate of [d=>d.soc_temp_mc=200000,d=>d.service_restarts=-1,d=>d.last_boot_reason='guessed overheating',
    d=>d.watchdog=true,d=>d.uptime_seconds=100000000000]){
    const item=health();mutate(item);assert.throws(()=>deep.validateHealth(JSON.stringify(item)),/Invalid/);
  }
});
test('Recovery: cannot declare contradictory verified state or identical A/B fallback',()=>{
  for(const mutate of [d=>d.active_slot='b',d=>{d.fallback_available=true;d.fallback_slot='unknown';},
    d=>{d.recovery_tested='observed';d.image_integrity='failed';},
    d=>{d.active_slot='a';d.fallback_slot='a';},d=>d.boot_medium='cloud',
    d=>d.secret_fel_key='abc']) {
    const d=recovery();mutate(d);assert.throws(()=>deep.validateRecovery(JSON.stringify(d)),/Invalid/);
  }
  assert.equal(deep.rows('recovery',recovery()).find(x=>x[0]==='Recovery test evidence')[1],'Not Tested');
});
test('Phones: four anonymous slots max, no names/addresses/duplicates, no switching connected/unknown slots',()=>{
  for(const mutate of [d=>d.slots[0].mac='AA:BB:CC:DD:EE:FF',d=>d.slots[0].state='active',
    d=>d.slots[0].can_select=true,d=>d.slots[1].slot=1,d=>d.slots[1].priority=1,
    d=>d.slots.push({slot:3,state:'connected',priority:3,can_select:false}),
    d=>d.slots.push(...Array(5).fill({slot:3,state:'paired',priority:null,can_select:false})),
    d=>d.session='none',d=>d.slots[1].can_select='true']) {
    const d=phones();mutate(d);assert.throws(()=>deep.validatePhones(JSON.stringify(d)),/Invalid/);
  }
});
function fakeDoc() {
  const nodes = new Map();
  function node() {return {textContent:'',children:[],disabled:false,className:'',attributes:{},events:new Map(),
    append(...items){this.children.push(...items);},replaceChildren(){this.children=[];},
    setAttribute(k,v){this.attributes[k]=v;},addEventListener(k,fn){this.events.set(k,fn);},
    click(){this.events.get('click')?.();},querySelectorAll(q){return q==='button'?this.children.flatMap(c=>c.children.filter(x=>x.type==='button')):[];}};}
  return {hidden:false,events:new Map(),addEventListener(k,fn){this.events.set(k,fn);},createElement:node,getElementById(id){if(!nodes.has(id))nodes.set(id,node());return nodes.get(id);}};
}
const flush = async () => {await new Promise(resolve=>setImmediate(resolve));await new Promise(resolve=>setImmediate(resolve));};
test('missing optional firmware routes show unavailable and no unsupported phone action can POST',async()=>{
  const doc=fakeDoc(), calls=[];
  const service=init(doc,async(url,options)=>{calls.push([url,options]);return {ok:false,status:404};},()=>clock);
  await flush();
  assert.deepEqual(calls.map(c=>c[0]),Object.values(deep.URLS));
  assert.ok(calls.every(([,opts])=>opts.method==='GET'&&opts.credentials==='same-origin'&&opts.redirect==='error'));
  for(const k of Object.keys(deep.URLS)) {
    assert.match(doc.getElementById(`${k}DeepMessage`).textContent,/unavailable \(404\)/);
    assert.equal(doc.getElementById(`${k}DeepData`).children.length,0);
  }
  assert.equal(await service.select(1,{textContent:''}),false);
  assert.equal(calls.length,5);
  service.status({links:{car_usb:'connected',phone_session:'connecting'}});
  assert.match(doc.getElementById('usbDeepFallback').textContent,/Connected/);
  service.status(null);
  assert.match(doc.getElementById('usbDeepFallback').textContent,/Unknown/);
  assert.match(doc.getElementById('phoneDeepFallback').textContent,/Unknown/);
});
test('all five fresh responses render, stale/error clears; recovery remains strictly read-only',async()=>{
  const map={'/api/v1/diagnostics/usb':usb(),'/api/v1/diagnostics/audio':audio(),
    '/api/v1/diagnostics/health':health(),'/api/v1/diagnostics/recovery':recovery(),'/api/v1/phones':phones()};
  let online=true, now=clock;
  const doc=fakeDoc();const service=init(doc,async(url)=>online?{ok:true,text:async()=>JSON.stringify(map[url])}:{ok:false,status:503},()=>now);
  await flush();
  assert.match(doc.getElementById('usbDeepData').children[1].children[1].textContent,/Configured/);
  assert.match(doc.getElementById('audioDeepData').children[3].children[1].textContent,/48,000 Hz/);
  assert.match(doc.getElementById('healthDeepData').children[1].children[1].textContent,/52.8 °C/);
  assert.match(doc.getElementById('recoveryDeepMessage').textContent,/not fully verified/);
  assert.equal(doc.getElementById('phonesDeepData').children.length,3);
  assert.equal(doc.getElementById('phonesDeepData').children[1].children[2].disabled,true);
  assert.equal(doc.getElementById('phonesDeepData').children[2].children[2].disabled,false);
  service.system({mem_total_bytes:500,mem_available_bytes:250,load_1:0.5});
  assert.match(doc.getElementById('healthSystemFallback').textContent,/50% RAM used/);
  for(const outcome of ['503','stale']) {
    online=outcome==='stale';
    if(online) now+=61000;
    for(const kind of Object.keys(deep.URLS)) {
      await service.refresh(kind);
      assert.equal(doc.getElementById(`${kind}DeepData`).children.length,0);
      assert.match(doc.getElementById(`${kind}DeepMessage`).textContent,new RegExp(outcome));
    }
  }
  service.system(null);
  assert.match(doc.getElementById('healthSystemFallback').textContent,/unavailable/);
});
test('phone selection needs advertised slot and two clicks, then one exact same-origin POST with no retry',async()=>{
  const doc=fakeDoc(), calls=[];let now=clock;
  const map={'/api/v1/diagnostics/usb':usb(),'/api/v1/diagnostics/audio':audio(),
    '/api/v1/diagnostics/health':health(),'/api/v1/diagnostics/recovery':recovery(),'/api/v1/phones':phones()};
  const service=init(doc,async(url,options)=>{
    calls.push([url,options]);
    return options.method==='POST'?{ok:true,status:202}:{ok:true,text:async()=>JSON.stringify(map[url])};
  },()=>now);
  await flush();
  const button=doc.getElementById('phonesDeepData').children[2].children[2];
  const unavailable=doc.getElementById('phonesDeepData').children[1].children[2];
  assert.equal(await service.select(1,unavailable),false);
  assert.equal(await service.select(2,button),false);
  assert.match(button.textContent,/Confirm switch/);
  assert.ok(calls.every(([,options])=>options.method==='GET'));
  now+=11000;
  assert.equal(await service.select(2,button),false,'expired first tap cannot command');
  assert.equal(await service.select(2,button),true);
  const posts=calls.filter(([,opts])=>opts.method==='POST');
  assert.equal(posts.length,1);
  assert.equal(posts[0][0],'/api/v1/phones/select');
  assert.equal(posts[0][1].credentials,'same-origin');
  assert.equal(posts[0][1].headers['Content-Type'],'application/json');
  assert.equal(posts[0][1].headers['X-CatPlay-Action'],'1');
  assert.deepEqual(JSON.parse(posts[0][1].body),{slot:2,confirm:true});
  assert.equal(await service.select(2,button),false,'accepted command cannot be replayed without fresh advertised state');
  assert.equal(calls.filter(([,o])=>o.method==='POST').length,1);
});

test('diagnostic insights report measured changes, never guessed rates or wraparound',()=>{
  const oldUsb=usb(),newUsb={...oldUsb,sampled_at:'2026-11-24T06:30:15Z',resets:5,disconnects:1,protocol_errors:1};
  const deltas=deep.compareCounters('usb',oldUsb,newUsb);
  assert.deepEqual(deltas,[['USB resets',3],['USB disconnects',0],['USB errors',1]]);
  const title=deep.sourceSummary('usb',newUsb,deltas);
  assert.match(title,/USB Configured/);
  assert.match(title,/\+3 usb resets since previous sample/);
  assert.doesNotMatch(title,/per second|\/s|Mbps/);
  const lower={...newUsb,sampled_at:'2026-11-24T06:30:30Z',resets:2};
  assert.deepEqual(deep.compareCounters('usb',newUsb,lower),[['USB disconnects',0],['USB errors',0]],
    'counter reset must not contribute negative, positive or fabricated zero resets');
  const oldAudio=audio(),newAudio={...oldAudio,sampled_at:'2026-11-24T06:30:15Z',underruns:8};
  assert.deepEqual(deep.compareCounters('audio',oldAudio,newAudio),[['Audio underruns',5],['Audio overruns',0]]);
  const oldHealth=health(),newHealth={...oldHealth,sampled_at:'2026-11-24T06:30:15Z',service_restarts:7,uptime_seconds:5};
  assert.deepEqual(deep.compareCounters('health',oldHealth,newHealth),[],
    'observed engine uptime reset makes all old cumulative counters incomparable');
  const gap={...oldUsb,sampled_at:'2026-11-24T06:35:00Z',resets:99};
  assert.deepEqual(deep.compareCounters('usb',oldUsb,gap),[]);
  assert.deepEqual(deep.compareCounters('usb',oldUsb,oldUsb),[],'duplicate timestamps not a valid interval');
  assert.match(deep.sourceSummary('health',health(),[]),/No comparable counter interval/);
});

test('phone freshness fence requires source younger than 30s and visible tab before two-tap POST',async()=>{
  const doc=fakeDoc();let now=clock;const calls=[];
  const fixtures={usb:usb(),audio:audio(),health:health(),recovery:recovery(),phones:phones()};
  const transport=async(url,options)=>{
    calls.push([url,options.method]);
    if(options.method==='POST')return {ok:true,status:202};
    const kind=Object.keys(deep.URLS).find(k=>deep.URLS[k]===url);
    return {ok:true,text:async()=>JSON.stringify(fixtures[kind])};
  };
  const svc=init(doc,transport,()=>now);await flush();
  const button=doc.getElementById('phonesDeepData').children[2].children[2];
  now+=30001;
  assert.equal(await svc.select(2,button),false);
  assert.equal(button.disabled,true,'outdated capability hint must be disabled');
  assert.match(doc.getElementById('phonesDeepMessage').textContent,/Refresh phones/);
  assert.equal(calls.filter(([url])=>url==='/api/v1/phones/select').length,0);
  fixtures.phones.sampled_at=new Date(now).toISOString();
  await svc.refresh('phones');
  doc.hidden=true;
  assert.equal(await svc.select(2,doc.getElementById('phonesDeepData').children[2].children[2]),false);
  assert.equal(calls.filter(([url])=>url==='/api/v1/phones/select').length,0);
  doc.hidden=false;
  await svc.refresh('phones');
  const freshButton=doc.getElementById('phonesDeepData').children[2].children[2];
  assert.equal(await svc.select(2,freshButton),false);
  assert.equal(await svc.select(2,freshButton),true);
  assert.equal(calls.filter(([url])=>url==='/api/v1/phones/select').length,1);
});

test('counter insight resets after unavailable source, never bridges an interruption',async()=>{
  const doc=fakeDoc();const samples=[usb(),{...usb(),sampled_at:'2026-11-24T06:30:15Z',resets:9}];
  let index=0;const t=()=>Date.parse('2026-11-24T06:30:30Z');
  const fetcher=async(url)=>{
    if(url===deep.URLS.usb){
      if(index===2){index++;return {ok:false};}
      return {ok:true,text:async()=>JSON.stringify(samples[Math.min(index++,1)])};
    }
    return {ok:false};
  };
  const svc=init(doc,fetcher,t);await flush();
  assert.match(doc.getElementById('usbDeepSummary').textContent,/No comparable counter interval/);
  await svc.refresh('usb');
  assert.match(doc.getElementById('usbDeepSummary').textContent,/\+7 usb resets since previous sample/);
  await svc.refresh('usb');
  assert.match(doc.getElementById('usbDeepSummary').textContent,/No fresh measurements available/);
  await svc.refresh('usb');
  assert.match(doc.getElementById('usbDeepSummary').textContent,/No comparable counter interval/);
});

test('review regression: phone inventory expiring between the first and second taps cannot POST',async()=>{
  const doc=fakeDoc(),calls=[];let now=clock;
  let current=phones();
  const server=async(url,opt)=>{
    calls.push([url,opt.method]);
    if(opt.method==='POST')return {ok:true,status:202};
    if(url===deep.URLS.phones)return {ok:true,text:async()=>JSON.stringify(current)};
    return {ok:false};
  };
  const svc=init(doc,server,()=>now);await flush();
  const button=doc.getElementById('phonesDeepData').children[2].children[2];
  now+=26000;
  assert.equal(await svc.select(2,button),false,'first tap still within 30 seconds');
  assert.match(button.textContent,/Confirm switch/);
  now+=3000;
  assert.equal(await svc.select(2,button),false,'second tap after the 30-second source fence cannot proceed');
  assert.match(doc.getElementById('phonesDeepMessage').textContent,/Refresh phones/);
  assert.equal(button.disabled,true);
  assert.equal(calls.filter(([,method])=>method==='POST').length,0);
  now+=30000;
  assert.equal(await svc.select(2,button),false,'long-open page cannot revive stale capability');
  assert.equal(calls.filter(([,method])=>method==='POST').length,0);
  current={...phones(),sampled_at:new Date(now).toISOString()};
  await svc.refresh('phones');
  const refreshed=doc.getElementById('phonesDeepData').children[2].children[2];
  assert.equal(await svc.select(2,refreshed),false);
  assert.equal(await svc.select(2,refreshed),true);
  assert.equal(calls.filter(([,method])=>method==='POST').length,1,
    'only a newly fetched explicit two-tap confirmation may submit');
});

test('bounded GET reader refuses announced oversized replies before download',async()=>{
  let consumed=0;
  const response={headers:{get(name){assert.equal(name,'content-length');return '4097';}},
    body:{getReader(){consumed++;throw Error('must not read oversized stream');}}};
  await assert.rejects(()=>deep.readBounded(response),/Invalid/);
  assert.equal(consumed,0);
  await assert.rejects(()=>deep.readBounded({...response,headers:{get(){return 'NaN';}}}),/Invalid/);
});

test('bounded GET reader accepts fragmented valid JSON and aborts oversized stream immediately',async()=>{
  const bytes=new TextEncoder().encode(JSON.stringify(usb()));
  const half=Math.floor(bytes.length/2);
  function response(pieces,header=null) {
    let cancelled=false, released=false, n=0;
    const out={
      headers:{get(){return header;}},
      body:{getReader(){return {async read(){return n<pieces.length?{done:false,value:pieces[n++]}:{done:true};},
        async cancel(){cancelled=true;},releaseLock(){released=true;}};}},
      state(){return {cancelled,released,n};},
    };
    return out;
  }
  const good=response([bytes.slice(0,half),bytes.slice(half)],String(bytes.length));
  const decoded=await deep.readBounded(good);
  assert.deepEqual(deep.validateUsb(decoded),usb());
  assert.deepEqual(good.state(),{cancelled:false,released:true,n:2});
  const big=response([new Uint8Array(4000),new Uint8Array(97),new Uint8Array(300)]);
  await assert.rejects(()=>deep.readBounded(big),/Invalid/);
  assert.deepEqual(big.state(),{cancelled:true,released:true,n:2},'abort after first over-limit chunk');
  const invalid=response([new Uint8Array([0xff,0xfe,0xfd])]);
  await assert.rejects(()=>deep.readBounded(invalid),/Invalid/);
  await assert.rejects(()=>deep.readBounded({text:async()=>('X'.repeat(4097))}),/Invalid/,
    'fallback transport also checks UTF8 size');
});

test('visual instrumentation panels show only simultaneous reported states and never imply hidden boot recovery',()=>{
  const u=deep.visualRows('usb',usb());
  assert.deepEqual(u.map(x=>x[0]),['Controller role','Enumeration now','Observed link speed','VBUS indication']);
  assert.deepEqual(u[1],['Enumeration now','Configured','good']);
  const bad={...usb(),enumeration:'failed',speed:'unknown',role:'unknown',vbus_present:null};
  const failed=deep.visualRows('usb',bad);
  assert.deepEqual(failed[1],['Enumeration now','Failed','bad']);
  assert.equal(failed[2][1],'Unknown');
  const a=deep.visualRows('audio',audio());
  assert.equal(a[0][1],'Active');assert.equal(a[1][1],'Head unit');
  assert.equal(a[2][1],'Phone');
  const stalled=deep.visualRows('audio',{...audio(),stream:'stalled'});
  assert.equal(stalled[0][2],'bad');
  const rec=deep.visualRows('recovery',recovery());
  assert.equal(rec[3][1],'Not Tested');
  assert.ok(rec.every(([name])=>!name.toLowerCase().includes('safe')),
    'a reported boot slot must never be represented as proof of safe recovery');
  const doc=fakeDoc();
  deep.renderVisual(doc,'recovery',recovery());
  const nodes=doc.getElementById('recoveryDeepVisual').children;
  assert.equal(nodes.length,4);
  assert.equal(nodes[0].children[1].textContent,'A');
  assert.equal(nodes[1].children[1].textContent,'B');
  assert.equal(doc.getElementById('recoveryDeepVisual').textContent,'');
});

test('stale advanced read clears the previous visual panels as well as the metric grid',async()=>{
  const doc=fakeDoc();let live=true;
  const service=init(doc,async(url)=>url===deep.URLS.usb && live?
    {ok:true,text:async()=>JSON.stringify(usb())}:{ok:false},()=>clock);
  await flush();
  assert.equal(doc.getElementById('usbDeepVisual').children.length,4);
  live=false;
  await service.refresh('usb');
  assert.equal(doc.getElementById('usbDeepVisual').children.length,0);
  assert.equal(doc.getElementById('usbDeepData').children.length,0);
  assert.match(doc.getElementById('usbDeepSummary').textContent,/No fresh measurements/);
});

test('phone cards order reported anonymous priority but select still uses actual slot',async()=>{
  const doc=fakeDoc();const value=phones();
  value.slots=[{slot:4,state:'paired',priority:3,can_select:true},
    {slot:2,state:'connected',priority:1,can_select:false},
    {slot:3,state:'disconnected',priority:2,can_select:true}];
  const svc=init(doc,async(url)=>url===deep.URLS.phones?
    {ok:true,text:async()=>JSON.stringify(value)}:{ok:false},()=>clock);
  await flush();
  const cards=doc.getElementById('phonesDeepData').children.slice(1);
  assert.deepEqual(cards.map(x=>x.children[0].textContent),['Phone slot 2','Phone slot 3','Phone slot 4']);
  assert.equal(cards[0].children[2].disabled,true);
  assert.equal(cards[1].children[2].disabled,false);
  assert.equal(await svc.select(3,cards[1].children[2]),false);
  assert.match(doc.getElementById('phonesDeepMessage').textContent,/slot 3/);
});

function manualTimers() {
  let seq=0,now=0;const jobs=new Map();
  return {setTimeout(cb,delay){const id=++seq;jobs.set(id,{cb,at:now+delay});return id;},
    clearTimeout(id){jobs.delete(id);},advance(ms){const end=now+ms;
      for(;;){const job=[...jobs].filter(([,v])=>v.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];
        if(!job)break;const [id,{cb,at}]=job;now=at;jobs.delete(id);cb();}
      now=end;}};
}
const ok=value=>({ok:true,text:async()=>JSON.stringify(value)});
test('read-only observations expire at 60s and phone controls at 30s without polling',async()=>{
  const doc=fakeDoc(),timers=manualTimers(),calls=[];let now=clock;
  const fixtures={usb:usb(),audio:audio(),health:health(),recovery:recovery(),phones:phones()};
  const svc=init(doc,async(url,opt)=>{calls.push([url,opt.method]);return ok(fixtures[Object.keys(deep.URLS).find(k=>deep.URLS[k]===url)]);},()=>now,timers);
  await flush();
  const button=doc.getElementById('phonesDeepData').children[2].children[2];
  assert.equal(await svc.select(2,button),false);
  now+=27000;timers.advance(27000);
  assert.equal(button.disabled,true);
  assert.equal(await svc.select(2,button),false);
  assert.equal(doc.getElementById('phonesDeepData').children.length,3);
  // Replacing one observation cancels its old timer.
  fixtures.usb.sampled_at=new Date(now).toISOString();
  await svc.refresh('usb');
  now+=30000;timers.advance(30000);
  for(const k of ['audio','health','recovery','phones'])assert.equal(doc.getElementById(k+'DeepData').children.length,0,k);
  assert.notEqual(doc.getElementById('usbDeepData').children.length,0);
  assert.equal(calls.length,6);
  now+=30000;timers.advance(30000);
  assert.equal(doc.getElementById('usbDeepData').children.length,0);
  assert.equal(calls.length,6);
});
test('hide/show invalidates pending GET and detached phone buttons; manual refresh restores',async()=>{
  const doc=fakeDoc(),timers=manualTimers(),requests=[];
  const svc=init(doc,(url,opt)=>url===deep.URLS.phones?new Promise(resolve=>requests.push({resolve,opt})):Promise.resolve({ok:false}),()=>clock,timers);
  doc.hidden=true;doc.events.get('visibilitychange')();
  assert.equal(requests[0].opt.signal.aborted,true);
  doc.hidden=false;doc.events.get('visibilitychange')();
  assert.equal(requests.length,1);
  const refresh=svc.refresh('phones');requests[1].resolve(ok(phones()));await refresh;
  const old=doc.getElementById('phonesDeepData').children[2].children[2];
  requests[0].resolve(ok({...phones(),slots:[]}));await flush();
  assert.equal(doc.getElementById('phonesDeepData').children.length,3);
  const again=svc.refresh('phones');
  assert.equal(old.disabled,true);
  assert.equal(await svc.select(2,old),false);
  requests[2].resolve(ok(phones()));await again;
  assert.equal(await svc.select(2,old),false);
  const fresh=doc.getElementById('phonesDeepData').children[2].children[2];
  assert.equal(await svc.select(2,fresh),false);
  assert.equal(fresh.textContent,'Confirm switch');
});
test('timeout abandons stalled GET and allows a newer sample',async()=>{
  const doc=fakeDoc(),timers=manualTimers(),requests=[];
  const svc=init(doc,(url,opt)=>url===deep.URLS.usb?new Promise(resolve=>requests.push({resolve,opt})):Promise.resolve({ok:false}),()=>clock,timers);
  timers.advance(4000);
  assert.equal(requests[0].opt.signal.aborted,true);
  const refresh=svc.refresh('usb');requests[1].resolve(ok({...usb(),resets:9}));await refresh;
  const current=doc.getElementById('usbDeepData').children;
  requests[0].resolve(ok(usb()));await flush();
  assert.equal(doc.getElementById('usbDeepData').children,current);
});

test('epoch advanced diagnostics render using response Date freshness', async () => {
  const doc = fakeDoc();
  const stamp = '1970-01-01T00:00:00Z';
  const fixtures = { usb: {...usb(), sampled_at: stamp}, audio: {...audio(), sampled_at: stamp},
    health: {...health(), sampled_at: stamp}, recovery: {...recovery(), sampled_at: stamp},
    phones: {...phones(), sampled_at: stamp} };
  init(doc, async (url) => {
    const kind = Object.keys(deep.URLS).find((key) => deep.URLS[key] === url);
    return { ok: true,
      headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:03 GMT' : null },
      text: async () => JSON.stringify(fixtures[kind]) };
  }, () => Date.parse('2026-12-29T00:00:00Z'));
  await flush();
  for (const kind of Object.keys(deep.URLS)) {
    assert.ok(doc.getElementById(`${kind}DeepData`).children.length > 0, kind);
  }
  assert.equal(doc.getElementById('phonesDeepData').children[2].children[2].disabled, false);
});
