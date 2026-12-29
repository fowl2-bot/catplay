'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const identity=require('./phone-identifiers.js');
const at=Date.parse('2026-11-24T10:00:30Z');
const fresh=()=>({schema_version:1,sampled_at:'2026-11-24T10:00:00Z',phones:[
  {slot:2,name:'Alice <script>alert(1)</script>',model:'Phone Ultra',
    bluetooth_mac:'AA:00:19:ff:BB:22',wifi_mac:null,device_id:'safe-source.v1:device-123'},
  {slot:1,name:null,model:null,bluetooth_mac:null,wifi_mac:null,device_id:null},
]});
function verify(dto,clock=at) {return identity.validate(JSON.stringify(dto),clock);}
function makeDom() {
  const nodes=new Map();
  class El {
    constructor(tag='div'){this.tagName=tag;this.textContent='';this.children=[];this.hidden=false;
      this.disabled=false;this.events=new Map();this.attributes={};this.className='';}
    addEventListener(k,fn){this.events.set(k,fn);}
    click(){this.events.get('click')?.();}
    append(...xs){this.children.push(...xs);}
    replaceChildren(){this.children=[];}
    setAttribute(k,v){this.attributes[k]=v;}
    set innerHTML(_){throw Error('No HTML injection permitted');}
  }
  const doc={hidden:false,events:new Map(),
    getElementById(id){if(!nodes.has(id))nodes.set(id,new El());return nodes.get(id);},
    createElement(tag){return new El(tag);},
    addEventListener(k,fn){this.events.set(k,fn);},
    toggleHidden(hidden){this.hidden=hidden;this.events.get('visibilitychange')?.();},
  };
  doc.getElementById('phoneIdentifiersData').hidden=true;
  return doc;
}
function makeStore(initial=null) {
  const table=new Map(initial===null?[]:[[identity.PREF,initial]]);const writes=[];
  return {table,writes,getItem(key){return table.get(key)??null;},
    setItem(key,value){writes.push(['set',key,value]);table.set(key,value);},
    removeItem(key){writes.push(['remove',key]);table.delete(key);}};
}
function service(doc=makeDom(),store=makeStore(),response=fresh(),now=at) {
  const calls=[];const watch={clock:now, data:response, mode:'ok'};
  const transport=async(url,options)=>{
    calls.push({url,options});
    if(typeof watch.mode==='number')return {status:watch.mode,ok:false};
    if(watch.mode==='bad')return {status:503,ok:false};
    return {status:200,ok:true,headers:{get(name){assert.equal(name,'content-length');return null;}},
      text:async()=>JSON.stringify(watch.data)};
  };
  const session=identity.init(doc,transport,store,()=>watch.clock,{setTimeout,clearTimeout});
  return {doc,store,calls,watch,session};
}
const connected=()=>({links:{phone_session:'connected'}});

test('identity DTO strict shape, null values, MAC and safe Unicode are allowed',()=>{
  assert.deepEqual(verify(fresh()),fresh());
  const x=fresh();x.phones[0].name='Zürich 📱';x.phones[0].model='iPhone';
  assert.equal(verify(x).phones[0].name,'Zürich 📱');
  assert.deepEqual(verify({...fresh(),phones:[]}).phones,[]);
});

test('identity parser rejects PII overlength, fields, controls, bidi, MAC and nonsecret ID violation',()=>{
  const cases=[
    x=>x.schema_version=2,x=>x.password='secret',x=>delete x.sampled_at,
    x=>x.phones[0].credential='TOKEN',x=>x.phones[0].slot=3.4,
    x=>x.phones[1].slot=2,x=>x.phones[0].name='x'.repeat(129),
    x=>x.phones[0].name='é'.repeat(65),x=>x.phones[0].name='New\nLine',
    x=>x.phones[0].name='   ',x=>x.phones[0].name='',
    x=>x.phones[0].name='bidi\u202Ertl',x=>x.phones[0].model='zero\u200Cwidth',
    x=>x.phones[0].model=5,x=>x.phones[0].bluetooth_mac='00:00:invalid',
    x=>x.phones[0].wifi_mac='aa:bb:cc:dd:ee:fg',
    x=>x.phones[0].device_id='token+secret',x=>x.phones[0].device_id=''.padEnd(65,'a'),
    x=>x.phones[0].device_id='',x=>x.phones.push(...Array(4).fill(x.phones[0])),
  ];
  for(const change of cases){const dto=fresh();change(dto);
    assert.throws(()=>verify(dto),/Invalid/,String(change));}
  assert.throws(()=>identity.validate(JSON.stringify(fresh()).repeat(100)),/Invalid/);
  assert.throws(()=>identity.validate('not json',at),/Invalid/);
  assert.throws(()=>identity.validate('null',at),/Invalid/);
  const x=fresh();x.sampled_at='2026-11-24T08:00:00Z';
  assert.throws(()=>verify(x),/Invalid/);
  x.sampled_at='2026-11-24T10:01:00Z';assert.throws(()=>verify(x),/Invalid/);
  x.sampled_at='2026-02-30T10:00:00Z';assert.throws(()=>verify(x),/Invalid/);
});

test('default anonymous: no identity request, storage mutation or visible identifiers on status polling',()=>{
  const {doc,store,calls,session}=service();
  assert.equal(session.isAlways(),false);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
  assert.match(doc.getElementById('phoneIdentifierPreference').textContent,/hidden by default/);
  for(let i=0;i<10;i++)session.status(connected());
  assert.equal(calls.length,0);
  assert.deepEqual(store.writes,[]);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
});

test('Show now is explicit local read-only POST and displays untrusted HTML as inert text',async()=>{
  const {doc,store,calls,session}=service();
  assert.equal(await session.reveal(),false,'not connected: cannot request');
  assert.equal(calls.length,0);
  session.status(connected());
  assert.equal(await session.reveal(),true);
  assert.equal(calls.length,1);
  assert.equal(calls[0].url,'/api/v1/phones/identifiers');
  assert.equal(calls[0].options.method,'POST');
  assert.equal(calls[0].options.mode,'same-origin');
  assert.equal(calls[0].options.cache,'no-store');
  assert.equal(calls[0].options.redirect,'error');
  assert.equal(calls[0].options.credentials,'same-origin');
  assert.equal(calls[0].options.headers['Content-Type'],'application/json');
  assert.equal(calls[0].options.headers['X-CatPlay-Action'],'1');
  assert.deepEqual(JSON.parse(calls[0].options.body),{confirm:true});
  const cards=doc.getElementById('phoneIdentifiersData');
  assert.equal(cards.hidden,false);
  assert.equal(cards.children.length,2);
  const values=cards.children[0].children[1].children;
  assert.equal(values[1].textContent,'Alice <script>alert(1)</script>');
  assert.equal(values[3].textContent,'Phone Ultra');
  assert.equal(values[7].textContent,'Not reported');
  assert.deepEqual(store.writes,[],'Show now must not touch persistence');
  session.status(null);
  assert.equal(cards.hidden,true);
  assert.equal(cards.children.length,0);
  assert.equal(store.table.size,0);
});

test('Show every time stores only preference, reopens once per connection, hides and resets completely',async()=>{
  const doc=makeDom(),store=makeStore();
  const {session,calls}=service(doc,store);
  session.status(connected());
  doc.getElementById('showPhoneIdentifiersAlways').click();
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(session.isAlways(),true);
  assert.deepEqual(store.writes,[['set',identity.PREF,'always']]);
  assert.equal(calls.length,1);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,false);
  for(let i=0;i<3;i++)session.status(connected());
  assert.equal(calls.length,1,'no repeated POST per status heartbeat');
  session.status(null);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
  session.status(connected());
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(calls.length,2,'new connection fetches with remembered opt-in');
  doc.toggleHidden(true);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  doc.toggleHidden(false);
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(calls.length,3,'re-visible opted-in tab may fetch once');
  doc.getElementById('hidePhoneIdentifiers').click();
  assert.equal(session.isAlways(),false);
  assert.equal(store.table.size,0);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  assert.deepEqual(store.writes.at(-1),['remove',identity.PREF]);
  session.status(null);session.status(connected());
  assert.equal(calls.length,3,'Hide means no automatic identity POST');
  // New instance for new browser tab reads only the stored preference.
  const next=service(makeDom(),store);
  next.session.status(connected());
  assert.equal(next.calls.length,0);
});

test('remembered preference is a string only; fresh reloaded tab auto-fetches once',async()=>{
  const doc=makeDom(),store=makeStore('always');
  const {session,calls}=service(doc,store);
  assert.equal(session.isAlways(),true);
  assert.equal(calls.length,0);
  session.status(connected());
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(calls.length,1);
  assert.equal(store.writes.length,0);
  assert.deepEqual([...store.table],[[identity.PREF,'always']]);
  assert.equal(doc.getElementById('phoneIdentityDisclosure').open,true,'remembered consent visibly expands details');
});

test('invalid/stale/failed server read never leaves previously displayed identifier bytes',async()=>{
  const {doc,watch,session,calls}=service();
  session.status(connected());
  assert.equal(await session.reveal(),true);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,2);
  for (watch.mode of [403,404,503]) {
    assert.equal(await session.reveal(),false);
    assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
    assert.match(doc.getElementById('phoneIdentifiersMessage').textContent,new RegExp(String(watch.mode)));
  }
  watch.mode='ok'; watch.clock+=65_000;
  assert.equal(await session.reveal(),false);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
  assert.match(doc.getElementById('phoneIdentifiersMessage').textContent,/stale/);
  assert.equal(calls.length,5,'no retry even after errors');
});

test('hidden browser tab and stale disconnect clear without any silent requests',async()=>{
  const {doc,session,calls}=service();
  session.status(connected());
  assert.equal(await session.reveal(),true);
  doc.toggleHidden(true);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  assert.equal(await session.reveal(),false);
  assert.equal(calls.length,1);
  doc.toggleHidden(false);
  assert.equal(calls.length,1,'Show now never auto-requests after visibility change');
});

test('bounded response preflights size, cancels large streaming responses, rejects bad UTF-8',async()=>{
  let consumed=0;
  const early={headers:{get(){return '4097';}},body:{getReader(){consumed++;throw Error('should not read');}}};
  await assert.rejects(()=>identity.readBounded(early),/Invalid/);
  assert.equal(consumed,0);
  const value=new TextEncoder().encode(JSON.stringify(fresh()));
  function stream(parts){let pos=0,cancelled=false,released=false;return {
    headers:{get(){return null;}},body:{getReader(){return {
      async read(){return pos<parts.length?{done:false,value:parts[pos++]}:{done:true};},
      async cancel(){cancelled=true;},releaseLock(){released=true;},
    };}},state(){return {pos,cancelled,released}}};}
  const good=stream([value.slice(0,12),value.slice(12)]);
  assert.equal(identity.validate(await identity.readBounded(good),at).phones.length,2);
  assert.equal(good.state().released,true);
  const big=stream([new Uint8Array(4000),new Uint8Array(100),new Uint8Array(100)]);
  await assert.rejects(()=>identity.readBounded(big),/Invalid/);
  assert.deepEqual(big.state(),{pos:2,cancelled:true,released:true});
  await assert.rejects(()=>identity.readBounded(stream([new Uint8Array([0xff])])),/Invalid/);
});


test('displayed identifiers expire at source TTL without refetching, even while phone status stays connected',async()=>{
  const {doc,watch,calls,session}=service();
  session.status(connected());
  assert.equal(await session.reveal(),true);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,false);
  watch.clock+=31000; // source was already 30s old when first read
  session.status(connected());
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  assert.match(doc.getElementById('phoneIdentifiersMessage').textContent,/expired/);
  assert.equal(calls.length,1,'expiry clears but does not initiate a new request');
});

test('simulated private storage failure does not turn disclosure into automatic cross-visit behavior',async()=>{
  const doc=makeDom();
  const broken={getItem(){throw Error('storage denied');},setItem(){throw Error('storage denied');},removeItem(){throw Error('storage denied');}};
  const {session,calls}=service(doc,broken);
  session.status(connected());
  doc.getElementById('showPhoneIdentifiersAlways').click();
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(calls.length,1,'one explicit request still allowed');
  assert.equal(session.isAlways(),false,'no false claim of remembered preference');
  assert.match(doc.getElementById('phoneIdentifierPreference').textContent,/hidden by default/);
});


test('Hide or disconnect mid-flight aborts and fences stale late identity bytes',async()=>{
  for (const mode of ['hide','disconnect']) {
    const doc=makeDom(),store=makeStore(),calls=[];
    let finish;
    const transport=(url,opt)=>{calls.push([url,opt]);return new Promise(resolve=>{finish=resolve;});};
    const session=identity.init(doc,transport,store,()=>at,{setTimeout,clearTimeout});
    session.status(connected());
    const pending=session.reveal();
    assert.equal(calls.length,1);
    if(mode==='hide')doc.getElementById('hidePhoneIdentifiers').click();
    else session.status(null);
    assert.equal(calls[0][1].signal.aborted,true);
    assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,false,
      'aborting must restore Show now immediately, before stalled fetch settles');
    assert.equal(doc.getElementById('showPhoneIdentifiersAlways').disabled,false,
      'aborting must restore Show every time immediately');
    finish({status:200,ok:true,text:async()=>JSON.stringify(fresh())});
    assert.equal(await pending,false);
    assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
    assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
    assert.equal(store.table.size,0);
  }
});

test('source expiry timer clears identifiers without any polling',async()=>{
  const doc=makeDom(),jobs=new Map();let id=0;
  const timers={setTimeout(cb,ms){jobs.set(++id,{cb,ms});return id;},clearTimeout(n){jobs.delete(n);}};
  const session=identity.init(doc,async()=>({status:200,ok:true,text:async()=>JSON.stringify(fresh())}),
    makeStore(),()=>at,timers);
  session.status(connected());
  assert.equal(await session.reveal(),true);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,false);
  // The 4-second request timeout was cancelled; only one privacy TTL remains.
  assert.equal(jobs.size,1);
  const remaining=jobs.values().next().value;
  assert.equal(remaining.ms,30000);
  remaining.cb();
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  assert.equal(doc.getElementById('phoneIdentifiersData').hidden,true);
  assert.match(doc.getElementById('phoneIdentifiersMessage').textContent,/expired/);
});


test('aborted stale request cannot override a newly connected explicit request or its controls',async()=>{
  const doc=makeDom(),store=makeStore();
  const requests=[];
  const server=(url,options)=>new Promise(resolve=>{requests.push({url,options,resolve});});
  const session=identity.init(doc,server,store,()=>at,{setTimeout,clearTimeout});
  session.status(connected());
  const first=session.reveal();
  assert.equal(requests.length,1);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,true);
  session.status(null);
  assert.equal(requests[0].options.signal.aborted,true);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,false);
  session.status(connected());
  const second=session.reveal();
  assert.equal(requests.length,2);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,true,
    'new request owns disabled controls until its own completion');
  requests[0].resolve({status:200,ok:true,text:async()=>JSON.stringify(fresh())});
  assert.equal(await first,false);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,true,
    'old finalizer must not re-enable controls for active new request');
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  const newest=fresh();newest.phones[0].name='New observed phone';
  requests[1].resolve({status:200,ok:true,text:async()=>JSON.stringify(newest)});
  assert.equal(await second,true);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,false);
  assert.equal(doc.getElementById('showPhoneIdentifiersAlways').disabled,false);
  assert.equal(doc.getElementById('phoneIdentifiersData').children[0].children[1].children[1].textContent,'New observed phone');
  assert.deepEqual(store.writes,[]);
});

test('hiding a tab mid-flight immediately restores both Show controls without replaying identifiers',async()=>{
  const doc=makeDom(),store=makeStore();let finish;
  const transport=()=>new Promise(resolve=>{finish=resolve;});
  const session=identity.init(doc,transport,store,()=>at,{setTimeout,clearTimeout});
  session.status(connected());
  const pending=session.reveal();
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,true);
  doc.toggleHidden(true);
  assert.equal(doc.getElementById('showPhoneIdentifiersNow').disabled,false);
  assert.equal(doc.getElementById('showPhoneIdentifiersAlways').disabled,false);
  finish({status:200,ok:true,text:async()=>JSON.stringify(fresh())});
  assert.equal(await pending,false);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0);
  doc.toggleHidden(false);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length,0,
    'Show now is not remembered when the user returns to the tab');
});

test('epoch identity observations validate against response Date', async () => {
  const doc = makeDom(), store = makeStore();
  const data = { ...fresh(), sampled_at: '1970-01-01T00:00:00Z' };
  const transport = async () => ({
    status: 200, ok: true,
    headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:03 GMT' : null },
    text: async () => JSON.stringify(data),
  });
  const timers = { setTimeout: () => 1, clearTimeout() {} };
  const session = identity.init(doc, transport, store, () => Date.parse('2026-12-29T00:00:00Z'), timers);
  session.status(connected());
  assert.equal(await session.reveal(), true);
  assert.equal(doc.getElementById('phoneIdentifiersData').children.length, 2);
});
