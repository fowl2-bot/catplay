/* Optional, source-observed PCM forwarding queue metrics. Read-only;
 * queue occupancy is not end-to-end playback latency or an audio XRUN. */
(function (root) {
  'use strict';
  const { requireOk, responseNow, requireFresh, unavailable, holder, flag, remember, forget } = typeof module !== 'undefined' && module.exports
    ? require('./device-response.js') : root.CatPlayDeviceResponse;
  const URL='/api/v1/diagnostics/audio/pipeline';
  const MAX_AGE=10000;
  const FIELDS=['schema_version','sampled_at','sample_rate_hz','channels','source_queued_ms',
    'output_queued_ms','source_capacity_ms','output_capacity_ms','source_overflow_samples',
    'output_overflow_samples','transferred_timeline_samples','transfer_ready'];
  // Newer firmware (#1142) may add this one counter; older payloads omit it.
  const OPTIONAL=['trimmed_samples'];
  const fail=()=>{throw new Error('Invalid audio queue sample');};
  function validate(raw,now=Date.now(),maxAge=MAX_AGE) {
    if(typeof raw!=='string'||new TextEncoder().encode(raw).length>4096) fail();
    let d;try{d=JSON.parse(raw);}catch{fail();}
    if(!d||typeof d!=='object'||Array.isArray(d)||FIELDS.some(key=>!Object.hasOwn(d,key)) ||
       Object.keys(d).some(key=>!FIELDS.includes(key)&&!OPTIONAL.includes(key)))fail();
    if(d.schema_version!==1)fail();
    if(typeof d.sampled_at!=='string'||d.sampled_at.length>35||
       !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/.test(d.sampled_at))fail();
    const t=Date.parse(d.sampled_at);
    const [y,m,day]=d.sampled_at.slice(0,10).split('-').map(Number);
    if(!Number.isFinite(t)||y<1970||y>2200||m<1||m>12||day<1||
       day>new Date(Date.UTC(y,m,0)).getUTCDate())fail();
    requireFresh(t,now,maxAge);
    for(const field of ['sample_rate_hz','channels','source_queued_ms','output_queued_ms',
      'source_capacity_ms','output_capacity_ms','source_overflow_samples','output_overflow_samples',
      'transferred_timeline_samples']) {
      if(!Number.isSafeInteger(d[field])||d[field]<0)fail();
    }
    if(Object.hasOwn(d,'trimmed_samples')&&
       (!Number.isSafeInteger(d.trimmed_samples)||d.trimmed_samples<0||d.trimmed_samples>1000000000000))fail();
    if(d.sample_rate_hz<8000||d.sample_rate_hz>192000||d.channels<1||d.channels>8 ||
       ['source_queued_ms','output_queued_ms','source_capacity_ms','output_capacity_ms'].some(k=>d[k]>20000)||
       d.source_overflow_samples>1000000000||d.output_overflow_samples>1000000000||
       d.transferred_timeline_samples>1000000000000)fail();
    if(d.source_queued_ms>d.source_capacity_ms||d.output_queued_ms>d.output_capacity_ms||
       typeof d.transfer_ready!=='boolean')fail();
    return d;
  }
  function init(doc,fetcher=root.fetch,clock=Date.now,timers=root) {
    const queues=doc.getElementById('audioPipelineQueues');
    const stats=doc.getElementById('audioPipelineStats');
    const status=doc.getElementById('audioPipelineMessage');
    let pending=null;
    let observed='';
    const held=holder(clock,timers,MAX_AGE,(stale)=>{
      flag(queues,stale);flag(stats,stale);
      status.textContent=stale??observed;
    });
    function clear(message) {
      held.reset();
      queues.replaceChildren();stats.replaceChildren();status.textContent=message;
    }
    // Keep the last sample, marked stale, unless the device refuses access.
    function lost(message,error) {
      if(error?.httpStatus!==403&&held.mark(message))return;
      clear(message);
    }
    const create=(tag,text,className)=>{
      const el=doc.createElement(tag);el.textContent=text;
      if(className)el.className=className;
      return el;
    };
    function render(d, now = clock()) {
      queues.replaceChildren();stats.replaceChildren();
      for(const [label,value,capacity] of [
        ['Phone-side PCM ring',d.source_queued_ms,d.source_capacity_ms],
        ['Car-bound PCM ring',d.output_queued_ms,d.output_capacity_ms],
      ]) {
        const box=create('article','','pcm-queue');
        const heading=create('div','','pcm-queue-head');
        heading.append(create('span',label),create('strong',`${value} / ${capacity} ms`));
        const track=create('div','','pcm-track');
        track.setAttribute('role','progressbar');
        track.setAttribute('aria-label',`${label} queue occupancy`);
        track.setAttribute('aria-valuemin','0');
        track.setAttribute('aria-valuenow',String(value));
        track.setAttribute('aria-valuemax',String(capacity));
        const bar=create('div','','pcm-track-fill');
        bar.setAttribute('style',`width:${capacity===0?0:Math.round(100*value/capacity)}%`);
        track.append(bar);box.append(heading,track);queues.append(box);
      }
      for(const [name,value] of [
        ['PCM format',`${d.sample_rate_hz.toLocaleString('en-AU')} Hz · ${d.channels} channels`],
        ['Forwarding ready',d.transfer_ready?'Yes':'No'],
        ['Source overflow backlog',`${d.source_overflow_samples.toLocaleString('en-AU')} samples`],
        ['Output overflow backlog',`${d.output_overflow_samples.toLocaleString('en-AU')} samples`],
        ['Timeline positions advanced',d.transferred_timeline_samples.toLocaleString('en-AU')],
        ...(Object.hasOwn(d,'trimmed_samples')?[['Music samples trimmed',`${d.trimmed_samples.toLocaleString('en-AU')} samples`]]:[]),
      ]) {
        const card=create('div','','metric');
        card.append(create('span',name,'metric-label'),create('span',value,'value'));
        stats.append(card);
      }
      observed=`PCM queue observation at ${d.sampled_at} (event-driven; not speaker latency)`;
      // Age from the source observation, not the time of the GET. A
      // future-tolerated timestamp cannot extend the fresh lifetime.
      held.live(Date.parse(d.sampled_at),now);
    }
    async function refresh() {
      if(pending||doc.hidden===true)return;
      const controller=new AbortController();
      const request={controller,timeout:null};
      pending=request;
      request.timeout=timers.setTimeout(()=>{
        controller.abort();
        if(pending===request) {
          pending=null;
          lost('PCM queue instrumentation unavailable. Request timed out. Refresh to retry.');
        }
      },4000);
      try {
        const reply=await fetcher(URL,{method:'GET',redirect:'error',cache:'no-store',credentials:'same-origin',signal:controller.signal});
        if(reply.status===403)forget('audio_pipeline');
        if(pending!==request||controller.signal.aborted)return;
        requireOk(reply);
        if(reply.status!==200)fail();
        const bounded=root.CatPlayDeepTools?.readBounded;
        if(!bounded)fail();
        const raw=await bounded(reply);
        if(pending!==request||controller.signal.aborted||doc.hidden===true)return;
        const now=responseNow(reply,clock);
        const d=validate(raw,now,Infinity);
        remember('audio_pipeline',raw,Date.parse(d.sampled_at),now,clock());
        render(d,now);
      } catch (error) {
        if(pending===request)lost(unavailable('PCM queue instrumentation',error,
          'No current forwarding sample. Refresh during active audio playback.'),error);
      } finally {
        timers.clearTimeout(request.timeout);
        if(pending===request)pending=null;
      }
    }
    doc.getElementById('reloadAudioPipeline').addEventListener('click',()=>{void refresh();});
    doc.getElementById('reloadAudioDeep').addEventListener('click',()=>{void refresh();});
    if(typeof doc.addEventListener==='function')doc.addEventListener('visibilitychange',()=>{
      if(doc.hidden===true) {
        if(pending) {
          const request=pending;
          pending=null;
          timers.clearTimeout(request.timeout);
          request.controller.abort();
        }
        lost('PCM queue measurements hidden while the tab is not visible.');
      } else {
        lost('PCM queue measurements paused. Refresh for current measurements.');
      }
    });
    void refresh();
    return {refresh,clear};
  }
  const api={URL,validate,init};
  if(typeof module!=='undefined'&&module.exports)module.exports=api;
  root.CatPlayAudioPipeline=api;
  if(typeof document!=='undefined'&&document.getElementById('audioPipelineQueues')) {
    root.CatPlayAudioPipelineSession=init(document);
  }
})(typeof window==='undefined'?globalThis:window);
