'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const {ACTIONS,validate,init}=require('./quick-actions.js');
const flush=()=>new Promise((r)=>setImmediate(r));
function doc(){const map=new Map();return{getElementById(id){if(!map.has(id))map.set(id,{disabled:false,textContent:'',events:new Map(),addEventListener(name,fn){this.events.set(name,fn);}});return map.get(id);}};}
test('action availability must be an exact allowlist, not arbitrary URL IDs',()=>{
  assert.deepEqual(validate(JSON.stringify({schema_version:1,available:['restart-service']})),['restart-service']);
  for(const raw of [{schema_version:1,available:['reboot-dongle','reboot-dongle']},
    {schema_version:1,available:['../../factoryreset']},
    {schema_version:1,available:ACTIONS.map(x=>x.id).concat('custom')},
    {schema_version:1,available:[null]},
    {schema_version:1,available:[],admin_token:'secret'}]) {
    assert.throws(()=>validate(JSON.stringify(raw)),/Invalid/);
  }
});
test('unsupported action does not send POST; action requires two explicit clicks, exact same-origin JSON POST',async()=>{
  const document=doc(), calls=[];let now=10000;
  const transport=async(url,opts)=>{calls.push([url,opts]);
    if(url==='/api/v1/actions')return{ok:true,text:async()=>JSON.stringify({schema_version:1,available:['restart-service']})};
    return{ok:true,status:202};};
  const service=init(document,transport,()=>now);
  await flush();
  const unsupported=document.getElementById('action-reboot-dongle');
  const supported=document.getElementById('action-restart-service');
  assert.equal(unsupported.disabled,true);
  assert.equal(supported.disabled,false);
  await service.run('reboot-dongle');
  assert.equal(calls.length,1);
  await service.run('restart-service');
  assert.equal(calls.length,1);
  assert.match(supported.textContent,/Confirm/);
  now+=11000;await service.run('restart-service');
  assert.equal(calls.length,1,'expired pending confirmation must not POST');
  await service.run('restart-service');
  assert.equal(calls.length,2);
  assert.equal(calls[1][0],'/api/v1/actions/restart-service');
  assert.equal(calls[1][1].method,'POST');
  assert.equal(calls[1][1].headers['Content-Type'],'application/json');
  assert.equal(calls[1][1].headers['X-CatPlay-Action'],'1');
  assert.equal(calls[1][1].body,'{"confirm":true}');
  assert.equal(calls[1][1].credentials,'same-origin');
  assert.equal(supported.disabled,true,'command should not be automatically re-issued');
  assert.match(document.getElementById('actionsMessage').textContent,/request accepted/);
});
test('a missing firmware route leaves all four actions disabled and no writes',async()=>{
  const document=doc(), seen=[];
  init(document,async(url,opts)=>{seen.push([url,opts.method]);return{ok:false,status:404};});
  await flush();
  assert.deepEqual(seen,[['/api/v1/actions','GET']]);
  assert.ok(ACTIONS.every(({id})=>document.getElementById('action-'+id).disabled));
  assert.match(document.getElementById('actionsMessage').textContent,/unavailable \(404\)/);
});

test('503 capability response and device cooldown keep commands disabled until refreshed',async()=>{
  const document=doc();let available=false;let posts=0;
  const service=init(document,async(_url,opts)=>{
    if(opts.method==='POST') {
      posts++;
      return {ok:false,status:429};
    }
    return available
      ? {ok:true,text:async()=>JSON.stringify({schema_version:1,available:['restart-service']})}
      : {ok:false,status:503};
  });
  await flush();
  const message=document.getElementById('actionsMessage');
  const button=document.getElementById('action-restart-service');
  assert.match(message.textContent,/503/);
  assert.equal(button.disabled,true);
  available=true;
  await service.refresh();
  assert.equal(button.disabled,false);
  await service.run('restart-service');
  await service.run('restart-service');
  assert.match(message.textContent,/cooling down/);
  assert.equal(button.disabled,true);
  await service.run('restart-service');
  assert.equal(posts,1);
});
