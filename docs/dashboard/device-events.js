/* Optional device-side flight recorder. No raw logs, identities or clocks:
 * event timestamps are monotonic milliseconds since this dongle boot. */
(function(root) {
  'use strict';
  const { requireOk, unavailable } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const EVENTS_URL = '/api/v1/events';
  const MAX_BYTES = 16384;
  const MAX_EVENTS = 128;
  const SOURCES = ['usb','phone','wifi','display','service','error'];
  const STATES = ['unknown','connecting','connected','disconnected','active','inactive','unavailable','failed','recovered'];
  const REASONS = ['none','not_reported','timeout','link_lost','usb_detached','peer_reset','service_restart','protocol_error'];
  function fail(){throw new Error('Invalid device event history');}
  function validate(raw) {
    if (typeof raw !== 'string' || raw.length > MAX_BYTES) fail();
    let d;try {d=JSON.parse(raw);}catch{fail();}
    if (!d || typeof d!=='object'||Array.isArray(d)||Object.keys(d).length!==3 ||
      !Object.hasOwn(d,'schema_version')||!Object.hasOwn(d,'events')||!Object.hasOwn(d,'truncated')||
      d.schema_version!==1 || !Array.isArray(d.events) || d.events.length>MAX_EVENTS || typeof d.truncated!=='boolean') fail();
    let seq=-1;let lastUptime=-1;
    for(const e of d.events){
      if (!e || typeof e!=='object'||Array.isArray(e)||Object.keys(e).length!==5||
        !['seq','uptime_ms','source','state','reason'].every(k=>Object.hasOwn(e,k))||
        !Number.isSafeInteger(e.seq)||e.seq<0||e.seq>4294967295||e.seq<=seq||
        !Number.isSafeInteger(e.uptime_ms)||e.uptime_ms<0||e.uptime_ms>1000000000000||e.uptime_ms<lastUptime||
        !SOURCES.includes(e.source)||!STATES.includes(e.state)||!REASONS.includes(e.reason))fail();
      seq=e.seq;lastUptime=e.uptime_ms;
    }
    return d;
  }
  function label(s){return s.replaceAll('_',' ').replace(/\b\w/g,c=>c.toUpperCase());}
  function render(d,doc){
    const list=doc.getElementById('deviceEventsList');list.replaceChildren();
    for(const event of d.events.slice().reverse()){
      const item=doc.createElement('li');
      const stamp=doc.createElement('time');stamp.textContent=`+${(event.uptime_ms/1000).toFixed(1)}s`;
      const value=doc.createElement('span');
      value.textContent=`${label(event.source)}: ${label(event.state)}${event.reason==='none'?'':` · ${label(event.reason)}`}`;
      item.append(stamp,value);list.append(item);
    }
    const exportButton = doc.getElementById('exportDeviceEvents');
    if (exportButton) exportButton.disabled = d.events.length === 0;
    doc.getElementById('deviceEventsMessage').textContent=d.events.length?
      `${d.events.length}${d.truncated?'+':''} device events retained in RAM since boot. Times are uptime, not wall clock.`:
      'No device events have been recorded this boot.';
  }
  function init(doc,fetcher=root.fetch){
    const list=doc.getElementById('deviceEventsList');
    const exportButton=doc.getElementById('exportDeviceEvents');
    let retained=[];
    let busy=false;
    async function refresh(){
      if(busy)return;
      busy=true;
      try{
        const controller=new AbortController();
        const timeout=setTimeout(()=>controller.abort(),4000);
        let raw;
        try {
          const response=await fetcher(EVENTS_URL,{method:'GET',credentials:'same-origin',redirect:'error',cache:'no-store',signal:controller.signal});
          requireOk(response);
          raw=await response.text();
        } finally {clearTimeout(timeout);}
        if(new TextEncoder().encode(raw).length>MAX_BYTES)fail();
        const data=validate(raw);
        retained=data.events.slice();
        render(data,doc);
      }catch(error){
        retained=[];
        list.replaceChildren();
        if(exportButton)exportButton.disabled=true;
        doc.getElementById('deviceEventsMessage').textContent=unavailable('Device-side event history',error,'No event ring was provided for the current boot. Refresh to retry.');
      }finally{busy=false;}
    }
    doc.getElementById('reloadDeviceEvents').addEventListener('click',()=>{void refresh();});
    if (exportButton) exportButton.addEventListener('click',()=>{
      if (!retained.length) return;
      const rows=retained.slice().reverse().map(e=>({
        time:`+${(e.uptime_ms/1000).toFixed(1)}s`,type:e.source,
        text:`${label(e.state)}${e.reason==='none'?'':` · ${label(e.reason)}`}`,
      }));
      // All content was validated against fixed enum sets; reuse the
      // spreadsheet-safe CSV encoder without sending anything to the network.
      const csv=root.CatPlayActivity.csv(rows);
      const url=URL.createObjectURL(new Blob([csv],{type:'text/csv;charset=utf-8'}));
      try{
        const a=doc.createElement('a');a.href=url;a.download='catplay-dongle-events.csv';
        doc.body.append(a);a.click();a.remove();
      }finally{setTimeout(()=>URL.revokeObjectURL(url),2000);}
    });
    void refresh();return {refresh};
  }
  const api={MAX_EVENTS,validate,render,init};
  if(typeof module!=='undefined'&&module.exports)module.exports=api;
  root.CatPlayEventFeed=api;
  if(typeof document!=='undefined'&&document.getElementById('deviceEventsList'))init(document);
})(typeof window==='undefined'?globalThis:window);
