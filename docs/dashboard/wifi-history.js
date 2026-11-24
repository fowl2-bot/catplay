/* Explicit tab-local Wi-Fi sampling. No polling before user starts it;
 * counter deltas are not rates and a reset must never produce a negative
 * value or a fabricated zero. AP RSSI is never inferred. */
(function (root) {
  'use strict';
  const MAX = 24;
  function createHistory(doc, timers = root) {
    const samples = [];
    let running = null;
    let last = null;
    const btn = doc.getElementById('wifiCaptureToggle');
    const clear = doc.getElementById('wifiCaptureClear');
    const msg = doc.getElementById('wifiCaptureMessage');
    function stop(reason) {
      if (running !== null) timers.clearInterval(running);
      running = null;
      btn.textContent = 'Start 15s capture';
      if (reason) msg.textContent = reason;
    }
    function renderChart(id, key, title) {
      const chart = doc.getElementById(id);
      chart.replaceChildren();
      const vals = samples.map(s=>s[key]);
      const valid = vals.filter(v=>v!==null);
      if (!valid.length) {
        const empty = doc.createElement('span');
        empty.className='graph-no-data';empty.textContent='No measured samples';chart.append(empty);
        chart.setAttribute('aria-label',`${title}: no measured samples`);
        return;
      }
      const max = Math.max(1,...valid);
      for (const sample of samples) {
        const v=sample[key];
        const bar=doc.createElement('span');
        bar.className=`graph-bar${sample.reset && key==='retryDelta'?' is-reset':''}`;
        bar.setAttribute('style',`--h:${v===null?0:Math.round(100*v/max)}%`);
        bar.setAttribute('title',sample.reset&&key==='retryDelta'?'Counter reset; interval excluded':v===null?'Not measured':String(v));
        chart.append(bar);
      }
      chart.setAttribute('aria-label',`${title}: ${valid.length} measured observations, maximum ${Math.max(...valid)}`);
    }
    function paint() {
      renderChart('wifiClientsChart','clients','Connected Wi-Fi clients');
      renderChart('wifiRetriesChart','retryDelta','TX retries per observed interval');
      const mostRecent=samples.at(-1);
      const retryLabel=mostRecent == null || mostRecent.retryDelta===null?'Awaiting two coherent retry counters':
        `${mostRecent.retryDelta.toLocaleString('en-AU')} additional TX retries since previous sample`;
      const resets=samples.filter(sample=>sample.reset).length;
      const notes=resets ? ` · ${resets} counter reset${resets===1?'':'s'} (excluded from deltas)` : '';
      const capture=running!==null?' · Capturing every 15s while visible':' · Capture stopped';
      msg.textContent = samples.length ? `${samples.length}/${MAX} measured samples · ${retryLabel}${notes}${capture}`:
        `No samples yet${capture}. Select Start capture or Refresh radio.`;
    }
    function record(data) {
      if (!data || typeof data.sampled_at!=='string')return;
      const t=Date.parse(data.sampled_at);
      if (!Number.isFinite(t)|| (last && t<=last.time))return;
      const clients=data.client_count;
      const retry=data.tx_retries;
      const reset=last?.retry!==null && last?.retry!==undefined && retry!==null && retry<last.retry;
      const retryDelta=last && retry!==null && last.retry!==null && retry>=last.retry ? retry-last.retry : null;
      samples.push({ time:t, clients:clients===null?null:clients, retryDelta, reset:Boolean(reset) });
      if(samples.length>MAX)samples.shift();
      last={time:t,retry};
      paint();
    }
    function unavailable() { if(running!==null) stop('Capture stopped: radio source unavailable. Existing observations remain tab-local.'); }
    btn.addEventListener('click',()=>{
      if(running!==null) { stop();paint();return; }
      // No persistent sampling, background logs, or automatic remote requests
      // until the user explicitly asks. Only reuses the existing fixed GET.
      running=timers.setInterval(()=>{
        if(doc.hidden!==true)doc.getElementById('reloadWifi').click();
      },15000);
      btn.textContent='Stop capture';
      doc.getElementById('reloadWifi').click();
      paint();
    });
    clear.addEventListener('click',()=>{samples.length=0;last=null;paint();});
    paint();
    return {record,unavailable,stop, samples};
  }
  const api={createHistory,MAX};
  if (typeof module!=='undefined'&&module.exports)module.exports=api;
  root.CatPlayRadioHistory=api;
  if(typeof document!=='undefined'&&document.getElementById('wifiCaptureToggle')) {
    root.CatPlayRadioHistorySession=createHistory(document);
  }
})(typeof window==='undefined'?globalThis:window);
