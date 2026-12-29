/* Read-only advanced diagnostics plus explicitly advertised phone selection.
 * No user identities, raw media, credentials, crash dumps, firmware flashing,
 * vehicle motion inference, external resources or generic command endpoints. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const LIMIT = 4096;
  const MAX_AGE = 60000;
  const PHONE_SELECTION_AGE = 30000;
  const COMPARE_AGE = 60000;
  const COUNTERS = {
    usb: [['resets','USB resets'],['disconnects','USB disconnects'],['protocol_errors','USB errors']],
    audio: [['underruns','Audio underruns'],['overruns','Audio overruns']],
    health: [['service_restarts','Service restarts'],['brownouts','Brownouts']],
  };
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
        ['USB role',show(d.role)],['Enumeration',show(d.enumeration)],['Link speed',show(d.speed)],
        ['VBUS observed',show(d.vbus_present)],['Advertised current',number(d.advertised_ma,' mA')],
        ['USB resets',number(d.resets,'')],['Disconnects',number(d.disconnects,'')],
        ['Protocol errors',number(d.protocol_errors,'')],['Last failure category',show(d.last_failure)],
      ];
      case 'audio': return [
        ['Stream',show(d.stream)],['Playback route',show(d.output_route)],['Microphone route',show(d.input_route)],
        ['Sample rate',number(d.sample_rate_hz,' Hz')],['Channels',number(d.channels,'')],
        ['Buffer target',number(d.buffer_ms,' ms')],['Underruns',number(d.underruns,'')],
        ['Overruns',number(d.overruns,'')],['Ducking',show(d.ducking)],
      ];
      case 'health': return [
        ['Uptime',number(d.uptime_seconds,' s')],
        ['SoC temperature',d.soc_temp_mc === null ? 'Unknown' : `${(d.soc_temp_mc/1000).toFixed(1)} °C`],
        ['Service restarts',number(d.service_restarts,'')],['Last boot reason',show(d.last_boot_reason)],
        ['Watchdog',show(d.watchdog)],['Brownouts observed',number(d.brownouts,'')],
      ];
      case 'recovery': return [
        ['Boot medium',show(d.boot_medium)],['Active slot',show(d.active_slot)],
        ['Fallback slot',show(d.fallback_slot)],['Fallback available',show(d.fallback_available)],
        ['Image integrity',show(d.image_integrity)],['Recovery test evidence',show(d.recovery_tested)],
        ['Last boot',show(d.last_boot)],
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
        ['VBUS indication',show(d.vbus_present),'neutral'],
      ];
      case 'audio': return [
        ['Stream now',show(d.stream),d.stream==='active'?'good':d.stream==='stalled'?'bad':d.stream==='starting'?'warning':'neutral'],
        ['Playback route',show(d.output_route),'neutral'],
        ['Microphone route',show(d.input_route),'neutral'],
        ['Ducking now',show(d.ducking),'neutral'],
      ];
      case 'health': return [
        ['SoC temperature',d.soc_temp_mc===null?'Unknown':`${(d.soc_temp_mc/1000).toFixed(1)} °C`,'neutral'],
        ['Watchdog reported',show(d.watchdog),'neutral'],
        ['Boot reason',show(d.last_boot_reason),'neutral'],
        ['Restart counter',number(d.service_restarts,''),'neutral'],
      ];
      case 'recovery': return [
        ['Reported active slot',show(d.active_slot),'neutral'],
        ['Reported fallback',show(d.fallback_slot),'neutral'],
        ['Image integrity',show(d.image_integrity),d.image_integrity==='failed'?'bad':'neutral'],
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

  // Cumulative counters are comparable only across two coherent, recent
  // observations. Never invent a rate, or turn counter wrap/reboot into a
  // negative value or a misleading 0-delta.
  function compareCounters(kind, previous, next) {
    if (!previous || !next || !COUNTERS[kind]) return [];
    const span=when(next.sampled_at)-when(previous.sampled_at);
    if (span <= 0 || span > COMPARE_AGE ||
        (kind==='health' && previous.uptime_seconds!==null && next.uptime_seconds!==null &&
         next.uptime_seconds < previous.uptime_seconds)) return [];
    return COUNTERS[kind].map(([key,title])=>{
      const before=previous[key],after=next[key];
      return before===null||after===null||after<before ? null : [title,after-before];
    }).filter(Boolean);
  }
  function sourceSummary(kind, current, changes) {
    const parts=[];
    if (kind==='usb') {
      parts.push(`USB ${show(current.enumeration)}`);
      if (current.speed!=='unknown')parts.push(`${show(current.speed)} speed observed`);
    } else if (kind==='audio') {
      parts.push(`${show(current.stream)} audio stream`);
      if (current.sample_rate_hz!==null)parts.push(`${current.sample_rate_hz.toLocaleString('en-AU')} Hz observed`);
    } else if (kind==='health') {
      parts.push(current.soc_temp_mc===null ? 'SoC temperature not reported' :
        `${(current.soc_temp_mc/1000).toFixed(1)} °C SoC temperature`);
      if (current.watchdog!=='unknown')parts.push(`Watchdog: ${show(current.watchdog)}`);
    }
    for (const [label,change] of changes) if (change>0)parts.push(`+${change.toLocaleString('en-AU')} ${label.toLowerCase()} since previous sample`);
    if (!changes.length)parts.push('No comparable counter interval yet');
    else if (changes.every(([,change])=>change===0))parts.push('No counter increases between these observations');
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
    const expiry = new Map();
    let capabilityExpiry = null;
    const slotAvailability = new Map();
    let phoneSampleAt = null;
    let lastPhoneLoadedAt = null;
    let confirm = null;
    const last = {usb:null,audio:null,health:null,recovery:null};
    let sending = false;
    const messages = {};
    function message(kind, value) { messages[kind] ||= doc.getElementById(`${kind}DeepMessage`); messages[kind].textContent=value; }
    function disableSelection() {
      if(capabilityExpiry!==null)timers.clearTimeout(capabilityExpiry);
      capabilityExpiry=null;
      confirm=null;slotAvailability.clear();
      for(const control of doc.getElementById('phonesDeepData').querySelectorAll?.('button') || [])control.disabled=true;
    }
    function clear(kind) {
      if(expiry.has(kind))timers.clearTimeout(expiry.get(kind));
      expiry.delete(kind);
      if(kind==='phones')disableSelection();
      doc.getElementById(`${kind}DeepData`).replaceChildren();
      doc.getElementById(`${kind}DeepVisual`)?.replaceChildren();
      if (kind === 'phones') { phoneSampleAt=null;lastPhoneLoadedAt=null; }
      else last[kind] = null;
      const summary=doc.getElementById(`${kind}DeepSummary`);
      if (summary)summary.textContent='No fresh measurements available.';
    }
    async function get(kind, request) {
      const response=await transport(URLS[kind],{method:'GET',redirect:'error',cache:'no-store',credentials:'same-origin',signal:request.controller.signal});
      requireOk(response);
      clockShift=responseNow(response,clock)-clock();
      if (active.get(kind)!==request) fail();
      const raw=await readBounded(response);
      if(active.get(kind)!==request||request.controller.signal.aborted||doc.hidden===true)fail();
      const value=VALIDATORS[kind](raw);
      requireFresh(when(value.sampled_at),deviceNow(),MAX_AGE);
      return value;
    }
    function remaining(sampledAt,maxAge) {
      return Math.max(0,Math.min(maxAge,maxAge-(deviceNow()-sampledAt)));
    }
    function scheduleExpiry(kind,data) {
      if(expiry.has(kind))timers.clearTimeout(expiry.get(kind));
      expiry.set(kind,timers.setTimeout(()=>{
        clear(kind);
        message(kind,`${friendly(kind)} observation expired. Refresh for current measurements.`);
      },remaining(when(data.sampled_at),MAX_AGE)));
    }
    function renderPhones(data) {
      const area=doc.getElementById('phonesDeepData');area.replaceChildren();
      disableSelection();
      phoneSampleAt=when(data.sampled_at);
      lastPhoneLoadedAt=deviceNow();
      const row=makeText(doc,'p',`Phone session: ${show(data.session)} · ${data.slots.length} anonymous slot${data.slots.length===1?'':'s'} reported`);
      row.className='micro';area.append(row);
      if (!data.slots.length) area.append(makeText(doc,'p','No known phone slots reported.'));
      // Priority is ordinal only, not a stable phone identity. Preserve the
      // exact anonymous slot number for server requests, regardless of sort.
      const ordered=data.slots.slice().sort((a,b)=>
        (a.priority??5)-(b.priority??5) || a.slot-b.slot);
      for (const phone of ordered) {
        const card=doc.createElement('article');card.className='phone-slot';
        const label=makeText(doc,'strong',`Phone slot ${phone.slot}`);
        const state=makeText(doc,'span',`${show(phone.state)} · priority ${phone.priority===null?'unknown':phone.priority}`);
        state.className='micro';
        if (phone.state==='connected') card.className+=' is-connected';
        card.append(label,state);
        const button=doc.createElement('button');
        button.type='button';button.className='ghost';button.textContent='Select phone';
        button.disabled=!phone.can_select||remaining(phoneSampleAt,PHONE_SELECTION_AGE)===0;button.setAttribute('aria-label',`Select anonymous phone slot ${phone.slot}`);
        if (!button.disabled) slotAvailability.set(phone.slot,button);
        button.addEventListener('click',()=>{void select(phone.slot,button);});
        card.append(button);area.append(card);
      }
      if(slotAvailability.size) {
        capabilityExpiry=timers.setTimeout(()=>{
          disableSelection();
          if(!sending)message('phones','Phone selection expired. Refresh phones before selecting a session.');
        },remaining(phoneSampleAt,PHONE_SELECTION_AGE));
      }
    }
    async function select(slot, button) {
      if (sending || active.has('phones') || !slotAvailability.has(slot) || slotAvailability.get(slot)!==button) return false;
      // The GET capability is a short-lived hint, not permission. A hidden
      // browser tab or old snapshot must never send a switch operation.
      const now=deviceNow();
      const stale=phoneSampleAt===null || lastPhoneLoadedAt===null ||
        now-phoneSampleAt >= PHONE_SELECTION_AGE || now-lastPhoneLoadedAt >= PHONE_SELECTION_AGE ||
        now-phoneSampleAt < -5000 || doc.hidden===true;
      if(stale) {
        disableSelection();
        message('phones','Phone slots are no longer fresh or this tab is hidden. Refresh phones before selecting a session.');
        return false;
      }
      if (!confirm || confirm.slot !== slot || now>confirm.until) {
        confirm={slot,until:now+10000};
        button.textContent='Confirm switch';
        message('phones',`Switching phone sessions may interrupt projection. Select Confirm switch for slot ${slot} within 10 seconds.`);
        return false;
      }
      sending=true;disableSelection();
      try {
        const controller=new AbortController();const timeout=setTimeout(()=>controller.abort(),4000);
        let reply;
        try {reply=await transport('/api/v1/phones/select', {
          method:'POST',credentials:'same-origin',redirect:'error',cache:'no-store',
          headers:{'Content-Type':'application/json','X-CatPlay-Action':'1'},
          body:JSON.stringify({slot,confirm:true}),signal:controller.signal,
        });} finally {clearTimeout(timeout);}
        if (!reply.ok || reply.status!==202) fail();
        message('phones',`Switch to phone slot ${slot} accepted. Refresh to verify the session changed.`);
        return true;
      } catch {
        message('phones','Phone switch unconfirmed. Refresh to check current state before retrying.');
        return false;
      } finally {sending=false;}
    }
    async function refresh(kind) {
      if (doc.hidden===true || active.has(kind) || (kind==='phones' && sending)) return;
      if(kind==='phones')disableSelection();
      const request={controller:new AbortController(),timeout:null};
      active.set(kind,request);
      request.timeout=timers.setTimeout(()=>{
        if(active.get(kind)!==request)return;
        active.delete(kind);request.controller.abort();
        clear(kind);
        message(kind,`${friendly(kind)} diagnostics unavailable. Request timed out. Refresh to retry.`);
      },4000);
      try {
        const data=await get(kind,request);
        if(active.get(kind)!==request||doc.hidden===true)return;
        if (kind==='phones') renderPhones(data);
        else {
          const changes=compareCounters(kind,last[kind],data);
          drawRows(doc,doc.getElementById(`${kind}DeepData`),rows(kind,data));
          renderVisual(doc,kind,data);
          const summary=doc.getElementById(`${kind}DeepSummary`);
          if(summary)summary.textContent=kind==='recovery' ?
            `Boot medium ${show(data.boot_medium)} · image integrity ${show(data.image_integrity)} · ${show(data.recovery_tested)} recovery evidence` :
            sourceSummary(kind,data,changes);
          last[kind]=data;
        }
        if (kind==='recovery') {
          const safe=data.recovery_tested==='observed' && data.image_integrity==='verified';
          message('recovery',safe ? 'Reported evidence: image integrity verified and a recovery path observed. Not a guarantee of unbrickable recovery.' :
            'Recovery is not fully verified. No flashing, switching or rollback controls are enabled.');
        } else if (kind==='phones') {
          message('phones',slotAvailability.size ? 'Selection enabled only for slots explicitly advertised by firmware. Confirm twice to switch.' : data.slots.some(p=>p.can_select) ? 'Phone selection expired. Refresh phones before selecting a session.' : 'Read-only phone slots. Switching is not advertised by this firmware.');
        } else message(kind,`Observed ${friendly(kind)} diagnostics · sampled ${data.sampled_at}`);
        scheduleExpiry(kind,data);
      } catch (error) {
        if(active.get(kind)===request) {
          clear(kind);
          message(kind,unavailable(`${friendly(kind)} diagnostics`,error));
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
    function status(snapshot) {
      const usb=doc.getElementById('usbDeepFallback');
      const phone=doc.getElementById('phoneDeepFallback');
      usb.textContent=`Head-unit USB link: ${show(snapshot?.links.car_usb)}`;
      phone.textContent=`Phone session: ${show(snapshot?.links.phone_session)}`;
    }
    function system(snapshot) {
      const item=doc.getElementById('healthSystemFallback');
      if(!snapshot) {
        item.textContent='System load and memory measurements unavailable or stale.';
        return;
      }
      const mem=snapshot.mem_total_bytes!==null && snapshot.mem_total_bytes>0 && snapshot.mem_available_bytes!==null && snapshot.mem_available_bytes<=snapshot.mem_total_bytes ?
        `${(100*(snapshot.mem_total_bytes-snapshot.mem_available_bytes)/snapshot.mem_total_bytes).toFixed(0)}% RAM used (estimate)`:'RAM use unknown';
      const load=snapshot.load_1===null?'Load average unknown':`1-minute load ${snapshot.load_1.toFixed(2)}`;
      item.textContent=`Measured system: ${mem} · ${load}. This is not a thermal or watchdog reading.`;
    }
    if (typeof doc.addEventListener==='function')doc.addEventListener('visibilitychange',()=>{
      if(doc.hidden===true){
        for(const [kind,request] of active) {
          active.delete(kind);timers.clearTimeout(request.timeout);request.controller.abort();
        }
        for(const kind of Object.keys(URLS)){
          clear(kind);
          message(kind,`${friendly(kind)} observations hidden. Refresh for current measurements.`);
        }
      }
    });
    return {refresh,select,status,system};
  }
  const api={URLS,validateUsb,validateAudio,validateHealth,validateRecovery,validatePhones,rows,visualRows,renderVisual,compareCounters,sourceSummary,readBounded,init};
  if(typeof module!=='undefined'&&module.exports)module.exports=api;
  root.CatPlayDeepTools=api;
  if(typeof document!=='undefined'&&document.getElementById('usbDeepData')){
    root.CatPlayDeepToolsSession=init(document);
  }
})(typeof window==='undefined'?globalThis:window);
