/* Read-only advanced diagnostics and the current anonymous phone session.
 * No user identities, raw media, credentials, crash dumps, firmware flashing,
 * vehicle motion inference, external resources or generic command endpoints. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const LIMIT = 4096;
  const MAX_AGE = 60000;
  const URLS = Object.freeze({
    usb: '/api/v1/diagnostics/usb',
    audio: '/api/v1/diagnostics/audio',
    health: '/api/v1/diagnostics/health',
    recovery: '/api/v1/diagnostics/recovery',
    phones: '/api/v1/phones',
  });
  const fail = () => { throw new Error('Invalid advanced diagnostic response'); };
  function shape(data, fields) {
    if (!data || typeof data !== 'object' || Array.isArray(data) ||
        Object.keys(data).length !== fields.length || fields.some((field) => !Object.hasOwn(data, field))) fail();
  }
  function integer(value, lo, hi, nullable = true) {
    if (value === null && nullable) return;
    if (!Number.isSafeInteger(value) || value < lo || value > hi) fail();
  }
  function choice(value, options) { if (!options.includes(value)) fail(); }
  function nullableChoice(value, options) { if (value !== null) choice(value, options); }
  function when(value) {
    if (typeof value !== 'string' || value.length > 35 ||
        !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(value)) fail();
    const date = Date.parse(value);
    const [y, m, d] = value.slice(0, 10).split('-').map(Number);
    if (!Number.isFinite(date) || y < 1970 || y > 2200 || m < 1 || m > 12 || d < 1 ||
        d > new Date(Date.UTC(y, m, 0)).getUTCDate()) fail();
    return date;
  }
  function base(data, keys) {
    shape(data, ['schema_version', 'sampled_at', ...keys]);
    if (data.schema_version !== 1) fail();
    when(data.sampled_at);
  }
  function parse(raw) {
    if (typeof raw !== 'string' || new TextEncoder().encode(raw).length > LIMIT) fail();
    try { return JSON.parse(raw); } catch { fail(); }
  }
  function validateUsb(raw) {
    const d = parse(raw);
    base(d, ['role','enumeration','speed','vbus_present','advertised_ma','resets','disconnects','protocol_errors','last_failure']);
    choice(d.role, ['unknown','device','host','dual_role']);
    choice(d.enumeration, ['unknown','detached','enumerating','configured','failed']);
    choice(d.speed, ['unknown','low','full','high','super']);
    if (d.vbus_present !== null && typeof d.vbus_present !== 'boolean') fail();
    integer(d.advertised_ma, 0, 5000);
    for (const key of ['resets','disconnects','protocol_errors']) integer(d[key],0,1000000000);
    nullableChoice(d.last_failure,['none','not_reported','timeout','enumeration','link_lost','usb_reset','protocol_error']);
    return d;
  }
  function validateAudio(raw) {
    const d = parse(raw);
    base(d,['stream','output_route','input_route','sample_rate_hz','channels','buffer_ms','underruns','overruns','ducking']);
    choice(d.stream,['unknown','stopped','starting','active','stalled']);
    choice(d.output_route,['unknown','none','headunit','phone','usb']);
    choice(d.input_route,['unknown','none','headunit','phone','usb']);
    integer(d.sample_rate_hz,8000,192000);
    integer(d.channels,1,8);
    integer(d.buffer_ms,0,2000);
    integer(d.underruns,0,1000000000);
    integer(d.overruns,0,1000000000);
    choice(d.ducking,['unknown','inactive','active']);
    return d;
  }
  function validateHealth(raw) {
    const d = parse(raw);
    base(d,['uptime_seconds','soc_temp_mc','service_restarts','last_boot_reason','watchdog','brownouts']);
    integer(d.uptime_seconds,0,10000000000);
    integer(d.soc_temp_mc,-40000,150000);
    integer(d.service_restarts,0,100000000);
    integer(d.brownouts,0,100000000);
    choice(d.last_boot_reason,['unknown','power_on','software_restart','watchdog','brownout','crash']);
    choice(d.watchdog,['unknown','armed','not_armed']);
    return d;
  }
  function validateRecovery(raw) {
    const d = parse(raw);
    base(d,['boot_medium','active_slot','fallback_slot','image_integrity','recovery_tested','fallback_available','last_boot']);
    choice(d.boot_medium,['unknown','nand','sd','spi','usb']);
    choice(d.active_slot,['unknown','a','b','single']);
    choice(d.fallback_slot,['unknown','a','b','none']);
    choice(d.image_integrity,['unknown','verified','failed']);
    choice(d.recovery_tested,['unknown','observed','not_tested']);
    choice(d.last_boot,['unknown','normal','fallback','failed']);
    if (d.fallback_available !== null && typeof d.fallback_available !== 'boolean') fail();
    if ((d.active_slot === 'a' && d.fallback_slot === 'a') ||
        (d.active_slot === 'b' && d.fallback_slot === 'b') ||
        (d.active_slot === 'single' && ['a','b'].includes(d.fallback_slot))) fail();
    if (d.fallback_available === true && ['none','unknown'].includes(d.fallback_slot)) fail();
    if (d.recovery_tested === 'observed' && d.image_integrity === 'failed') fail();
    return d;
  }
  function validatePhones(raw) {
    const d = parse(raw);
    base(d, ['session','slots']);
    choice(d.session,['unknown','none','connecting','connected']);
    if (!Array.isArray(d.slots) || d.slots.length > 4) fail();
    const ids = new Set(); const priorities = new Set();
    let active = 0;
    for (const p of d.slots) {
      shape(p,['slot','state','priority','can_select']);
      integer(p.slot,1,4,false);
      if (ids.has(p.slot)) fail(); ids.add(p.slot);
      choice(p.state,['unknown','paired','connecting','connected','disconnected']);
      integer(p.priority,1,4);
      if (p.priority !== null) {
        if (priorities.has(p.priority)) fail();
        priorities.add(p.priority);
      }
      if (typeof p.can_select !== 'boolean') fail();
      if (p.state === 'connected') active++;
      if (p.can_select && (p.state === 'unknown' || p.state === 'connected')) fail();
    }
    if (active > 1 || (active === 1 && d.session !== 'connected') ||
        (d.session==='connected' && active!==1)) fail();
    return d;
  }
  const VALIDATORS = {usb:validateUsb,audio:validateAudio,health:validateHealth,recovery:validateRecovery,phones:validatePhones};
  const friendly = (s) => String(s).replaceAll('_',' ').replace(/\b[a-z]/g,(m)=>m.toUpperCase());
  const show = (value) => value === null || value === undefined || value === 'unknown' ? 'Unknown' :
    typeof value === 'boolean' ? (value ? 'Yes' : 'No') : value==='headunit' ? 'Head unit' : friendly(value);
  const number = (value, unit) => value === null ? 'Unknown' : `${value.toLocaleString('en-AU')}${unit}`;
  function drawRows(doc, area, rows) {
    area.replaceChildren();
    for (const [name, value] of rows) {
      const row=doc.createElement('div');row.className='metric';
      const left=doc.createElement('span');left.className='metric-label';left.textContent=name;
      const right=doc.createElement('span');right.className='value';right.textContent=value;
      row.append(left,right);area.append(row);
    }
  }
  function rows(kind, d) {
    switch(kind) {
      case 'usb': return [
        ['Controller role',show(d.role)],['Enumeration',show(d.enumeration)],['Link speed',show(d.speed)],
      ];
      case 'audio': return [
        ['Stream',show(d.stream)],['Playback route',show(d.output_route)],['Microphone route',show(d.input_route)],
        ['Sample rate',number(d.sample_rate_hz,' Hz')],['Channels',number(d.channels,'')],
        ['Buffer target',number(d.buffer_ms,' ms')],
        ['Underruns',number(d.underruns,'')],['Overruns',number(d.overruns,'')],
      ];
      case 'health': return [
        ['Uptime',number(d.uptime_seconds,' s')],['Last boot reason',show(d.last_boot_reason)],
        ['Watchdog',show(d.watchdog)],['Service restarts',number(d.service_restarts,'')],
      ];
      case 'recovery': return [
        ['Boot medium',show(d.boot_medium)],['Active slot',show(d.active_slot)],
        ['Fallback slot',show(d.fallback_slot)],['Fallback available',show(d.fallback_available)],
        ['Image integrity',show(d.image_integrity)],
        ['Recovery test evidence',show(d.recovery_tested)],['Last boot',show(d.last_boot)],
      ];
    }
    return [];
  }
  function makeText(doc, tag, text) { const elem=doc.createElement(tag);elem.textContent=text;return elem; }
  // These tiles show simultaneous CURRENT observations. They are not
  // histories, confirmation that an earlier phase succeeded, or recovery
  // guarantees. No credentials, raw media or device identifiers enter DOM.
  function visualRows(kind, d) {
    switch (kind) {
      case 'usb': return [
        ['Controller role',show(d.role),'neutral'],
        ['Enumeration now',show(d.enumeration),d.enumeration==='configured'?'good':d.enumeration==='failed'?'bad':d.enumeration==='enumerating'?'warning':'neutral'],
        ['Observed link speed',show(d.speed),'neutral'],
      ];
      case 'audio': return [
        ['Stream now',show(d.stream),d.stream==='active'?'good':d.stream==='stalled'?'bad':d.stream==='starting'?'warning':'neutral'],
        ['Playback route',show(d.output_route),'neutral'],
        ['Microphone route',show(d.input_route),'neutral'],
      ];
      case 'health': return [
        ['Watchdog reported',show(d.watchdog),'neutral'],
        ['Boot reason',show(d.last_boot_reason),'neutral'],
        ['Restart counter',number(d.service_restarts,''),'neutral'],
      ];
      case 'recovery': return [
        ['Reported active slot',show(d.active_slot),'neutral'],
        ['Reported fallback',show(d.fallback_slot),'neutral'],
        ['Fallback available',show(d.fallback_available),d.fallback_available===true?'good':'neutral'],
        ['Image integrity',show(d.image_integrity),d.image_integrity==='failed'?'bad':d.image_integrity==='verified'?'good':'neutral'],
        ['Recovery test evidence',show(d.recovery_tested),'neutral'],
      ];
      default:return [];
    }
  }
  function renderVisual(doc, kind, d) {
    const area=doc.getElementById(`${kind}DeepVisual`);
    if (!area)return;
    area.replaceChildren();
    for(const [label,value,tone] of visualRows(kind,d)) {
      const card=doc.createElement('article');card.className=`evidence-node tone-${tone}`;
      const caption=makeText(doc,'span',label);caption.className='micro';
      const reading=makeText(doc,'strong',value);reading.className='evidence-value';
      card.append(caption,reading);area.append(card);
    }
  }

  function sourceSummary(kind, current) {
    const parts=[];
    if (kind==='usb') {
      parts.push(`USB ${show(current.enumeration)}`);
      if (current.role!=='unknown')parts.push(`Controller role ${show(current.role)}`);
      if (current.speed!=='unknown')parts.push(`${show(current.speed)} speed observed`);
    } else if (kind==='audio') {
      parts.push(`${show(current.stream)} audio stream`);
      if (current.sample_rate_hz!==null)parts.push(`${current.sample_rate_hz.toLocaleString('en-AU')} Hz observed`);
      if (current.output_route!=='unknown')parts.push(`Playback route ${show(current.output_route)}`);
    } else if (kind==='health') {
      parts.push(`Watchdog ${show(current.watchdog)}`);
      parts.push(`Last boot reason ${show(current.last_boot_reason)}`);
      if (current.service_restarts!==null)parts.push(`Service restarts ${current.service_restarts}`);
    }
    return parts.join(' · ');
  }
  // Limit network memory consumption on modern streaming browsers. The
  // fallback still checks UTF-8 size after response.text() for older/mocked
  // transports. Server-side response caps remain necessary independently.
  async function readBounded(response) {
    const length=response.headers?.get?.('content-length');
    if (length !== null && length !== undefined &&
        (!/^(0|[1-9][0-9]*)$/.test(length) || Number(length)>LIMIT)) fail();
    const reader=response.body?.getReader?.();
    if (!reader) {
      const text=await response.text();
      if (new TextEncoder().encode(text).length>LIMIT) fail();
      return text;
    }
    const chunks=[];
    let bytes=0;
    try {
      while(true) {
        const part=await reader.read();
        if(part.done)break;
        if(!(part.value instanceof Uint8Array))fail();
        bytes+=part.value.byteLength;
        if(bytes>LIMIT) {
          try {await reader.cancel();}catch { /* abort best-effort */ }
          fail();
        }
        chunks.push(part.value);
      }
    } finally {reader.releaseLock?.();}
    const data=new Uint8Array(bytes);let offset=0;
    for(const chunk of chunks){data.set(chunk,offset);offset+=chunk.length;}
    try {return new TextDecoder('utf-8',{fatal:true}).decode(data);}catch {fail();}
  }
  function init(doc, transport = root.fetch, clock = Date.now, timers = root) {
    let clockShift = 0;
    const deviceNow = () => clock() + clockShift;
    const active = new Map();
    const held = new Map();
    const messages = {};
    function message(kind, value) { messages[kind] ||= doc.getElementById(`${kind}DeepMessage`); messages[kind].textContent=value; }
    const current = {};
    function held_(kind) {
      if(!held.has(kind))held.set(kind,holder(clock,timers,MAX_AGE,(stale,first)=>{
        for(const id of [`${kind}DeepData`,`${kind}DeepVisual`])flag(doc.getElementById(id),stale);
        const summary=doc.getElementById(`${kind}DeepSummary`);
        if(summary&&current[kind])summary.textContent=(stale?'Stale: ':'')+current[kind].summary;
        message(kind,stale??current[kind].message);
        if(stale&&first&&kind==='audio')root.CatPlayGlitchTimelineSession?.audioUnavailable();
      }));
      return held.get(kind);
    }
    function clear(kind) {
      held.get(kind)?.reset();
      delete current[kind];
      doc.getElementById(`${kind}DeepData`).replaceChildren();
      doc.getElementById(`${kind}DeepVisual`)?.replaceChildren();
      const summary=doc.getElementById(`${kind}DeepSummary`);
      if (summary)summary.textContent='No fresh measurements available.';
    }
    // Keep the last observation, marked stale, unless the device refuses access.
    function lost(kind,text,error) {
      if(error?.httpStatus!==403&&held.get(kind)?.mark(text))return;
      if(kind==='audio')root.CatPlayGlitchTimelineSession?.audioUnavailable();
      clear(kind);
      message(kind,text);
    }
    async function get(kind, request) {
      const response=await transport(URLS[kind],{method:'GET',redirect:'error',cache:'no-store',credentials:'same-origin',signal:request.controller.signal});
      requireOk(response, kind);
      clockShift=responseNow(response,clock)-clock();
      if (active.get(kind)!==request) fail();
      const raw=await readBounded(response);
      if(active.get(kind)!==request||request.controller.signal.aborted||doc.hidden===true)fail();
      const value=VALIDATORS[kind](raw);
      requireFresh(when(value.sampled_at),deviceNow(),Infinity);
      remember(kind,raw,when(value.sampled_at),deviceNow(),clock());
      return value;
    }
    function renderPhones(data) {
      const area=doc.getElementById('phonesDeepData');area.replaceChildren();
      const row=makeText(doc,'p',`Phone session: ${show(data.session)} · ${data.slots.length} anonymous slot${data.slots.length===1?'':'s'} reported`);
      row.className='micro';area.append(row);
      if (!data.slots.length) {
        area.append(makeText(doc,'p','No connected phone slot reported.'));
        return;
      }
      // Priority is ordinal only, not a stable phone identity.
      const ordered=data.slots.slice().sort((a,b)=>
        (a.priority??5)-(b.priority??5) || a.slot-b.slot);
      for (const phone of ordered) {
        const card=doc.createElement('article');card.className='phone-slot';
        const label=makeText(doc,'strong',`Phone slot ${phone.slot}`);
        const state=makeText(doc,'span',`${show(phone.state)} · priority ${phone.priority===null?'unknown':phone.priority}`);
        state.className='micro';
        if (phone.state==='connected') card.className+=' is-connected';
        card.append(label,state);area.append(card);
      }
    }
    async function refresh(kind) {
      if (doc.hidden===true || active.has(kind)) return;
      const request={controller:new AbortController(),timeout:null};
      active.set(kind,request);
      request.timeout=timers.setTimeout(()=>{
        if(active.get(kind)!==request)return;
        active.delete(kind);request.controller.abort();
        lost(kind,`${friendly(kind)} diagnostics unavailable. Request timed out. Refresh to retry.`);
      },4000);
      try {
        const data=await get(kind,request);
        if(active.get(kind)!==request||doc.hidden===true)return;
        if (kind==='audio' && deviceNow()-when(data.sampled_at)<=MAX_AGE) root.CatPlayGlitchTimelineSession?.audio(data);
        if (kind==='phones') renderPhones(data);
        else {
          drawRows(doc,doc.getElementById(`${kind}DeepData`),rows(kind,data));
          renderVisual(doc,kind,data);
          const summary=doc.getElementById(`${kind}DeepSummary`);
          if(summary)summary.textContent=kind==='recovery' ?
            `Boot medium ${show(data.boot_medium)} · active slot ${show(data.active_slot)} · fallback slot ${show(data.fallback_slot)} · last boot ${show(data.last_boot)}` :
            sourceSummary(kind,data);
        }
        if (kind==='recovery') {
          message('recovery',data.recovery_tested==='observed'
            ? 'A fallback boot was observed from U-Boot boot markers. No flashing, switching or rollback controls are enabled.'
            : 'Recovery fallback was not observed on this boot. No flashing, switching or rollback controls are enabled.');
        } else if (kind==='phones') {
          message('phones','Read-only phone session. Names and identifiers are only shown after an explicit request below; there are no switching controls.');
        } else message(kind,`Observed ${friendly(kind)} diagnostics · sampled ${data.sampled_at}`);
        current[kind]={message:doc.getElementById(`${kind}DeepMessage`).textContent,
          summary:doc.getElementById(`${kind}DeepSummary`)?.textContent??''};
        held_(kind).live(when(data.sampled_at),deviceNow());
      } catch (error) {
        if(active.get(kind)===request) {
          lost(kind,unavailable(`${friendly(kind)} diagnostics`,error),error);
        }
      } finally {
        timers.clearTimeout(request.timeout);
        if(active.get(kind)===request)active.delete(kind);
      }
    }
    for (const kind of Object.keys(URLS)) {
      doc.getElementById(`reload${friendly(kind)}Deep`).addEventListener('click',()=>{void refresh(kind);});
      void refresh(kind);
    }
    // Feed existing status into read-only glanceable facts, with stale values
    // cleared by the existing status owner on failed/future/malformed reads.
    function status(snapshot, stale = false) {
      const suffix=stale?' (stale)':'';
      const usb=doc.getElementById('usbDeepFallback');
      const phone=doc.getElementById('phoneDeepFallback');
      usb.textContent=`Head-unit USB link: ${show(snapshot?.links.car_usb)}${suffix}`;
      phone.textContent=`Phone session: ${show(snapshot?.links.phone_session)}${suffix}`;
    }
    function system(snapshot, stale = false) {
      const item=doc.getElementById('healthSystemFallback');
      if(!snapshot) {
        item.textContent='System load and memory measurements unavailable or stale.';
        return;
      }
      const mem=snapshot.mem_total_bytes!==null && snapshot.mem_total_bytes>0 && snapshot.mem_available_bytes!==null && snapshot.mem_available_bytes<=snapshot.mem_total_bytes ?
        `${(100*(snapshot.mem_total_bytes-snapshot.mem_available_bytes)/snapshot.mem_total_bytes).toFixed(0)}% RAM used (estimate)`:'RAM use unknown';
      const load=snapshot.load_1===null?'Load average unknown':`1-minute load ${snapshot.load_1.toFixed(2)}`;
      item.textContent=`${stale?'Stale, last measured system':'Measured system'}: ${mem} · ${load}. This is not a thermal or watchdog reading.`;
    }
    if (typeof doc.addEventListener==='function')doc.addEventListener('visibilitychange',()=>{
      if(doc.hidden===true){
        for(const [kind,request] of active) {
          active.delete(kind);timers.clearTimeout(request.timeout);request.controller.abort();
        }
        for(const kind of Object.keys(URLS)){
          const text=`${friendly(kind)} observations hidden. Refresh for current measurements.`;
          if(!held.get(kind)?.mark(text))message(kind,text);
        }
      }
    });
    return {refresh,status,system};
  }
  const api={URLS,validateUsb,validateAudio,validateHealth,validateRecovery,validatePhones,rows,visualRows,renderVisual,sourceSummary,readBounded,init};
  if(typeof module!=='undefined'&&module.exports)module.exports=api;
  root.CatPlayDeepTools=api;
  if(typeof document!=='undefined'&&document.getElementById('usbDeepData')){
    root.CatPlayDeepToolsSession=init(document);
  }
})(typeof window==='undefined'?globalThis:window);
