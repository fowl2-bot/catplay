'use strict';
const test=require('node:test');const assert=require('node:assert/strict');
const {validate,render,init,MAX_EVENTS}=require('./device-events.js');
function doc(){const nodes=new Map();function el(){return{textContent:'',children:[],events:new Map(),append(...xs){this.children.push(...xs);},replaceChildren(){this.children=[];},addEventListener(k,fn){this.events.set(k,fn);}};}
return{createElement:el,getElementById(id){if(!nodes.has(id))nodes.set(id,el());return nodes.get(id);}};}
const sample=()=>({schema_version:1,truncated:false,events:[
  {seq:1,uptime_ms:1000,source:'usb',state:'connected',reason:'none'},
  {seq:2,uptime_ms:2100,source:'phone',state:'disconnected',reason:'timeout'},
]});
test('strict bounded monotonic device event ring cannot embed identifiers or raw logs',()=>{
  assert.deepEqual(validate(JSON.stringify(sample())),sample());
  const cases=[d=>d.events.push({seq:3,uptime_ms:0,source:'usb',state:'active',reason:'none'}),
    d=>d.events[1].reason='password',d=>d.events[1].source='bluetooth_name',
    d=>d.events[0].vin='secret',d=>d.events[1].uptime_ms=-1,d=>d.events[1].seq=1,
    d=>d.truncated='false',d=>d.schema_version=7,d=>d.events=Array(MAX_EVENTS+1).fill(sample().events[0])];
  for(const mutate of cases){const d=sample();mutate(d);assert.throws(()=>validate(JSON.stringify(d)),/Invalid/);}
});
test('device event renderer shows monotonic time, categorical cause only, latest first',()=>{
  const document=doc();render(sample(),document);
  const list=document.getElementById('deviceEventsList');
  assert.equal(list.children.length,2);
  assert.equal(list.children[0].children[0].textContent,'+2.1s');
  assert.match(list.children[0].children[1].textContent,/Phone: Disconnected · Timeout/);
  assert.match(document.getElementById('deviceEventsMessage').textContent,/since boot/);
});
test('missing or error device feed clears previously observed events and uses GET only',async()=>{
  const document=doc(),calls=[];let status=200;
  const service=init(document,async(url,opts)=>{calls.push([url,opts.method,opts.credentials]);return status===200?{ok:true,text:async()=>JSON.stringify(sample())}:{ok:false,status};});
  await new Promise(r=>setImmediate(r));
  assert.equal(document.getElementById('deviceEventsList').children.length,2);
  for (status of [503,404]) {
    await service.refresh();
    assert.equal(document.getElementById('deviceEventsList').children.length,0);
    assert.equal(document.getElementById('exportDeviceEvents').disabled,true);
    assert.match(document.getElementById('deviceEventsMessage').textContent,new RegExp(String(status)));
  }
  assert.ok(calls.every(([url,method,credentials])=>url==='/api/v1/events'&&method==='GET'&&credentials==='same-origin'));
});
