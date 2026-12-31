/* Separate, consent-gated phone identity display. The anonymous status
 * endpoint never includes identity data. Every reveal is one explicit,
 * confirmed POST. Nothing is persisted, exported, logged or re-requested
 * automatically; identifiers live only in the DOM until expiry, hide,
 * session change or the tab being hidden. Phone selection is out of scope. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL='/api/v1/phones/identifiers';
  const LIMIT=4096;
  const MAX_AGE=60000;
  const FIELDS=['slot','name','model','bluetooth_mac','wifi_mac','device_id'];
  const textEncoder=new TextEncoder();
  const fail=()=>{throw new Error('Invalid phone identity response');};
  function shape(value,fields) {
    if (!value || typeof value!=='object' || Array.isArray(value) ||
        Object.keys(value).length!==fields.length || fields.some(key=>!Object.hasOwn(value,key))) fail();
  }
  function stamp(value) {
    if (typeof value!=='string' || value.length>35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(value)) fail();
    const time=Date.parse(value);
    const [year,month,day]=value.slice(0,10).split('-').map(Number);
    if(!Number.isFinite(time)||year<1970||year>2200||month<1||month>12||day<1||
       day>new Date(Date.UTC(year,month,0)).getUTCDate()) fail();
    return time;
  }
  function boundedName(value) {
    if(value===null) return;
    if(typeof value!=='string' || !value.trim() || textEncoder.encode(value).length>128 ||
      /[\p{Cc}\p{Cf}\p{Cs}\p{Zl}\p{Zp}]/u.test(value)) fail();
  }
  function boundedMac(value) {
    if(value===null)return;
    if(typeof value!=='string'||! /^(?:[0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}$/.test(value))fail();
  }
  function validate(raw, now=Date.now()) {
    if(typeof raw!=='string'||textEncoder.encode(raw).length>LIMIT) fail();
    let data;try{data=JSON.parse(raw);}catch{fail();}
    shape(data,['schema_version','sampled_at','phones']);
    if(data.schema_version!==1)fail();
    requireFresh(stamp(data.sampled_at),now,MAX_AGE);
    if(!Array.isArray(data.phones)||data.phones.length>4)fail();
    const slots=new Set();
    for(const phone of data.phones) {
      shape(phone,FIELDS);
      if(!Number.isSafeInteger(phone.slot)||phone.slot<1||phone.slot>4||slots.has(phone.slot))fail();
      slots.add(phone.slot);
      boundedName(phone.name);boundedName(phone.model);
      boundedMac(phone.bluetooth_mac);boundedMac(phone.wifi_mac);
      if(phone.device_id!==null && (typeof phone.device_id!=='string'||
         phone.device_id.length<1||phone.device_id.length>64||
         !/^[A-Za-z0-9._:-]+$/.test(phone.device_id)))fail();
    }
    return data;
  }
  async function readBounded(reply) {
    const size=reply.headers?.get?.('content-length');
    if(size!==null&&size!==undefined && (!/^(0|[1-9]\d*)$/.test(size)||Number(size)>LIMIT)) fail();
    const reader=reply.body?.getReader?.();
    if(!reader) {
      const value=await reply.text();
      if(textEncoder.encode(value).length>LIMIT)fail();
      return value;
    }
    const parts=[];let bytes=0;
    try {
      while(true) {
        const part=await reader.read();
        if(part.done)break;
        if(!(part.value instanceof Uint8Array))fail();
        bytes+=part.value.length;
        if(bytes>LIMIT){try{await reader.cancel();}catch{/* best effort */}fail();}
        parts.push(part.value);
      }
    } finally {reader.releaseLock?.();}
    const data=new Uint8Array(bytes);let offset=0;
    for(const part of parts){data.set(part,offset);offset+=part.length;}
    try{return new TextDecoder('utf-8',{fatal:true}).decode(data);}catch{fail();}
  }
  function init(doc,transport=root.fetch,clock=Date.now,timers=root,prefs=root.CatPlayPrefs) {
    const now=doc.getElementById('showPhoneIdentifiersNow');
    const hide=doc.getElementById('hidePhoneIdentifiers');
    const msg=doc.getElementById('phoneIdentifiersMessage');
    const container=doc.getElementById('phoneIdentifiersData');
    const note=doc.getElementById('phoneIdentifierPreference');
    let connected=false, fetching=false;
    let sequence=0, controller=null, expiryTimer=null, expiresAt=null;
    let clockShift=0;
    const deviceNow=()=>clock()+clockShift;
    function preference() {
      note.textContent='Identifiers are hidden by default and are never saved or exported.';
    }
    function clear() {
      if(expiryTimer!==null)timers.clearTimeout(expiryTimer);
      expiryTimer=null;expiresAt=null;
      container.replaceChildren();container.hidden=true;
    }
    function cancel() {
      sequence++;controller?.abort();controller=null;fetching=false;clear();
      // The canceled request's finally block no longer owns the generation.
      // Restore controls now, even if its fetch never settles after abort.
      disableButtons(false);
    }
    const blockedText=()=>prefs?.blockedMessage?.('phone_identifiers')||null;
    function disableButtons(on){now.disabled=on||blockedText()!==null;}
    // The device preference allow_phone_identifiers=false removes any visible
    // identifiers at once. It limits this local feature; it is not authentication.
    function enforce() {
      const text=blockedText();
      if(text!==null){cancel();msg.textContent=text;}
      else if(now.disabled&&!fetching){disableButtons(false);msg.textContent='Identifiers are available again. Choose Show now to request them.';}
    }
    function render(phones) {
      clear();
      if(!phones.length) {
        const p=doc.createElement('p');p.className='micro';p.textContent='No identifiers reported by this source.';
        container.append(p);
      }
      for(const phone of phones) {
        const card=doc.createElement('article');card.className='identity-slot';
        const title=doc.createElement('strong');title.textContent=`Reported phone slot ${phone.slot}`;
        const items=doc.createElement('dl');items.className='identity-values';
        for(const [key,label] of [
          ['name','Name'],['model','Model'],['bluetooth_mac','Bluetooth MAC'],
          ['wifi_mac','Wi-Fi MAC'],['device_id','Device identifier'],
        ]) {
          const dt=doc.createElement('dt');dt.textContent=label;
          const dd=doc.createElement('dd');dd.textContent=phone[key]??'Not reported';
          items.append(dt,dd);
        }
        card.append(title,items);container.append(card);
      }
      container.hidden=false;
    }
    async function reveal() {
      const blocked=blockedText();
      if(blocked!==null){cancel();msg.textContent=blocked;return false;}
      if(!connected || doc.hidden===true || fetching) {
        if(!connected)msg.textContent='Connect a phone before requesting identifiers.';
        return false;
      }
      cancel();
      fetching=true;disableButtons(true);
      const current=sequence;
      const abort=new AbortController();controller=abort;
      const timeout=timers.setTimeout(()=>abort.abort(),4000);
      try {
        const reply=await transport(URL,{
          method:'POST',mode:'same-origin',credentials:'same-origin',redirect:'error',cache:'no-store',
          headers:{'Content-Type':'application/json','X-CatPlay-Action':'1'},
          body:JSON.stringify({confirm:true}),signal:abort.signal,
        });
        requireOk(reply);
        if(reply.status!==200)fail();
        const serverNow=responseNow(reply,clock);
        clockShift=serverNow-clock();
        const data=validate(await readBounded(reply),deviceNow());
        if(sequence!==current||!connected||doc.hidden===true||abort.signal.aborted)return false;
        render(data.phones);
        doc.getElementById('phoneIdentityDisclosure').open=true;
        // Keeping the tab foregrounded must not keep an old identifier
        // observation on screen indefinitely. The timeout never re-fetches.
        expiresAt=stamp(data.sampled_at)+MAX_AGE;
        expiryTimer=timers.setTimeout(()=>{
          if(current!==sequence)return;
          clear();
          msg.textContent='Identifier observation expired. Choose Show now to request a fresh reading.';
        },Math.max(0,expiresAt-deviceNow()));
        expiryTimer?.unref?.();
        msg.textContent=`Identifiers displayed from one explicit, current device observation (${data.phones.length} reported).`;
        return true;
      } catch (error) {
        if(sequence===current){
          clear();
          msg.textContent=unavailable('Identifiers',error,'No current identifier observation. Choose Show now to retry.');
        }
        return false;
      } finally {
        timers.clearTimeout(timeout);
        if(sequence===current){fetching=false;controller=null;disableButtons(false);}
      }
    }
    function status(snapshot) {
      const active=snapshot?.links?.phone_session==='connected';
      if(!active) {
        if(connected||fetching||!container.hidden){cancel();msg.textContent='Identifiers hidden: phone disconnected or status unavailable.';}
        connected=false;return;
      }
      if(!connected){connected=true;}
      if(expiresAt!==null && deviceNow()>=expiresAt){
        clear();msg.textContent='Identifier observation expired. Choose Show now to refresh.';
      }
    }
    now.addEventListener('click',()=>{void reveal();});
    hide.addEventListener('click',()=>{
      cancel();
      msg.textContent='Identifiers hidden.';
    });
    doc.addEventListener?.('visibilitychange',()=>{
      if(doc.hidden===true){cancel();msg.textContent='Identifiers hidden while this tab is not visible.';}
    });
    prefs?.onChange?.(enforce);
    preference();clear();enforce();
    return {reveal,status,hide:()=>hide.click()};
  }
  const api={URL,LIMIT,validate,readBounded,init};
  if(typeof module!=='undefined'&&module.exports)module.exports=api;
  root.CatPlayPhoneIdentifiers=api;
  if(typeof document!=='undefined'&&document.getElementById('showPhoneIdentifiersNow')) {
    root.CatPlayPhoneIdentifiersSession=init(document);
  }
})(typeof window==='undefined'?globalThis:window);
