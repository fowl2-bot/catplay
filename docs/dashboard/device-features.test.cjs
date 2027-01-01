'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { validateWifi, validateFirmware, status, init } = require('./device-features.js');
const now = Date.parse('2026-11-23T09:00:00Z');
const wifi = () => ({schema_version:1, sampled_at:'2026-11-23T09:00:00Z', state:'connected', mode:'ap',
  channel:36, frequency_mhz:5180, signal_dbm:null, client_count:1,tx_retries:12,disconnects:2});
const firmware = () => ({schema_version:1, sampled_at:'2026-11-23T09:00:00Z', firmware_version:'v1.0',
  kernel_release:'5.4.0', rootfs_version:'2026-11-01', build_id:'abc123', storage_total_bytes:1073741824,
  storage_free_bytes:536870912, update_state:'unknown'});
function fakeDoc() {
  const nodes = new Map();
  function elem(tag='div') { return {tag, textContent:'',children:[],className:'',events:new Map(),
    append(...xs){this.children.push(...xs);}, replaceChildren(){this.children=[];},
    addEventListener(event,fn){this.events.set(event,fn);}}; }
  return { createElement:elem, getElementById(id){if(!nodes.has(id)) nodes.set(id,elem());return nodes.get(id);} };
}
const flush = () => new Promise((r)=>setImmediate(r));
test('Wi-Fi diagnostic payload is strict and never fabricates AP RSSI', () => {
  assert.deepEqual(validateWifi(JSON.stringify(wifi())),wifi());
  for(const mutate of [
    d=>d.serial='secret', d=>d.signal_dbm=-40, d=>d.channel=0, d=>d.client_count=65,
    d=>d.frequency_mhz=99999, d=>d.schema_version=2, d=>d.mode='<script>',
    d=>d.sampled_at='yesterday', d=>d.tx_retries=-1,
  ]) { const d=wifi();mutate(d);assert.throws(()=>validateWifi(JSON.stringify(d)),/Invalid|invalid|Unsupported/); }
  const sta=wifi();sta.mode='station';sta.client_count=null;sta.signal_dbm=-50;
  assert.equal(validateWifi(JSON.stringify(sta)).signal_dbm,-50);
  assert.throws(() => validateWifi(JSON.stringify({...sta,client_count:1})),/invalid/i);
  assert.throws(() => validateWifi(JSON.stringify({...sta,state:'disconnected'})),/invalid/i);
});
test('firmware metadata validation refuses unknown keys, identifiers and inconsistent storage',()=>{
  assert.deepEqual(validateFirmware(JSON.stringify(firmware())),firmware());
  for(const mutate of [
    d=>d.password='unsafe',d=>d.build_id='<script>',d=>d.storage_free_bytes=2**50,
    d=>d.storage_free_bytes=-1,d=>d.update_state='successfully_flashed',d=>d.kernel_release='x'.repeat(73),
    d=>d.schema_version=0,d=>d.firmware_version={value:'v1'},
  ]) {const d=firmware();mutate(d);assert.throws(()=>validateFirmware(JSON.stringify(d)),/Invalid|invalid|Unsupported/);}
});
test('firmware and Wi-Fi always display actual status-v1 fields or Unknown',()=>{
  const doc=fakeDoc();const data=JSON.parse(fs.readFileSync(path.join(__dirname,'sample-status-v1.json'),'utf8'));
  status(data,doc);
  assert.equal(doc.getElementById('firmwareEngine').textContent,data.revisions.engine || 'Unknown');
  assert.equal(doc.getElementById('wifiLinkState').textContent,data.links.wifi);
  status(null,doc);
  assert.equal(doc.getElementById('wifiLinkState').textContent,'Unknown');
  assert.equal(doc.getElementById('firmwareEngine').textContent,'Unknown');
});
test('optional Wi-Fi and firmware GETs keep the last data marked stale on failure',async()=>{
  const doc=fakeDoc();let mode=200;let current=now;const seen=[];
  const fetcher=async (url,options)=>{ seen.push([url,options.method,options.credentials,options.redirect]);
    return mode===200 ? {ok:true,text:async()=>JSON.stringify(url.includes('wifi')?wifi():firmware())} : {ok:false,status:mode}; };
  const service=init(doc,fetcher,()=>current);await flush();
  assert.deepEqual(seen.map(x=>x[0]),['/api/v1/diagnostics/wifi','/api/v1/firmware']);
  assert.ok(seen.every(x=>x[1]==='GET'&&x[2]==='same-origin'&&x[3]==='error'));
  assert.match(doc.getElementById('wifiDetailsMessage').textContent,/Observed/);
  assert.equal(doc.getElementById('wifiDetails').children.length,7);
  const lab=(i)=>doc.getElementById('wifiDetails').children[i].children;
  assert.deepEqual([lab(5)[0].textContent,lab(5)[1].textContent,lab(6)[0].textContent,lab(6)[1].textContent],['Station TX retries','12','Station disconnects','2']);
  assert.equal(doc.getElementById('wifiDetails').children[2].children[1].textContent,'36');
  assert.ok(!doc.getElementById('wifiDetails').children.some((row)=>row.children[0].textContent.includes('signal')));
  assert.match(doc.getElementById('firmwareDetailsMessage').textContent,/Observed device build and storage/);
  assert.equal(doc.getElementById('firmwareDetails').children.length,6);
  assert.equal(doc.getElementById('firmwareDetails').children[1].children[1].textContent,'5.4.0');
  assert.equal(doc.getElementById('firmwareDetails').children[0].children[1].textContent,'v1.0');
  assert.deepEqual(doc.getElementById('firmwareDetails').children.map((row)=>row.children[0].textContent),
    ['Firmware version','Kernel','Root filesystem','Build','Storage capacity','Storage available']);
  for (const outcome of [404, 503, 'stale']) {
    mode=outcome==='stale'?200:outcome;
    if (outcome==='stale') current+=61000;
    await service.wifi();
    await service.firmware();
    for (const id of ['wifiDetails','firmwareDetails']) {
      assert.ok(doc.getElementById(id).children.length>0);
      assert.match(doc.getElementById(id+'Message').textContent,outcome==='stale'?/^Stale \(last seen 61s ago\)/:new RegExp(`^Stale.*${outcome}`));
    }
  }
});

test('Wi-Fi and firmware observations turn stale from the sampling time without polling',async()=>{
  const doc=fakeDoc();
  const scheduled=new Map();
  let reads=0, id=0;
  const timers={
    setTimeout(callback, delay) { scheduled.set(++id,{callback,delay}); return id; },
    clearTimeout(key) { scheduled.delete(key); },
  };
  init(doc,async url=>{
    reads++;
    return {ok:true,text:async()=>JSON.stringify(url.includes('wifi')?wifi():firmware())};
  },()=>now+55000,timers);
  await flush();
  assert.equal(scheduled.size,2);
  for (const {callback,delay} of [...scheduled.values()]) {
    assert.equal(delay,5000);
    callback();
  }
  assert.equal(doc.getElementById('wifiDetails').children.length,7);
  assert.equal(doc.getElementById('firmwareDetails').children.length,6);
  assert.match(doc.getElementById('wifiDetailsMessage').textContent,/^Stale/);
  assert.match(doc.getElementById('firmwareDetailsMessage').textContent,/^Stale/);
  assert.equal(reads,2);
});

test('epoch Wi-Fi and firmware snapshots use response Date freshness', async () => {
  const doc = fakeDoc();
  const fetcher = async (url) => {
    const d = url.includes('wifi') ? wifi() : firmware();
    d.sampled_at = '1970-01-01T00:00:00Z';
    return {
      ok: true,
      headers: { get: (name) => name === 'date' ? 'Thu, 01 Jan 1970 00:00:03 GMT' : null },
      text: async () => JSON.stringify(d),
    };
  };
  init(doc, fetcher, () => Date.parse('2026-12-29T00:00:00Z'), { setTimeout: () => 1, clearTimeout() {} });
  await flush();
  assert.ok(doc.getElementById('wifiDetails').children.length > 0);
  assert.ok(doc.getElementById('firmwareDetails').children.length > 0);
});

test('Wi-Fi station counters distinguish zero from unknown',async()=>{
  for (const [value,text] of [[0,'0'],[null,'Unknown']]) {
    const doc=fakeDoc();
    init(doc,async url=>({ok:true,text:async()=>JSON.stringify(url.includes('wifi')?{...wifi(),tx_retries:value,disconnects:value}:firmware())}),()=>now);
    await flush();
    const rows=doc.getElementById('wifiDetails').children;
    assert.equal(rows[5].children[1].textContent,text);
    assert.equal(rows[6].children[1].textContent,text);
  }
});
