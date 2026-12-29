/* Explicit tab-local Wi-Fi sampling. No polling before user starts it;
 * counter deltas are not rates and a reset must never produce a negative
 * value or a fabricated zero. AP RSSI is never inferred. */
(function (root) {
  'use strict';
  const MAX = 24;
  const MAX_INTERVAL_MS = 45000;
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
      last = null; // never bridge a manual pause with a made-up interval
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
        bar.className=`graph-bar${(sample.reset || sample.gap) && key==='retryDelta'?' is-reset':''}`;
        bar.setAttribute('style',`--h:${v===null?0:Math.round(100*v/max)}%`);
        bar.setAttribute('title',sample.reset&&key==='retryDelta'?'Counter reset; interval excluded':
          sample.gap&&key==='retryDelta'?'Gap or radio configuration changed; interval excluded':
          v===null?'Not measured':String(v));
        chart.append(bar);
      }
      chart.setAttribute('aria-label',`${title}: ${valid.length} measured observations, maximum ${Math.max(...valid)}`);
    }
    function renderLedger() {
      const body=doc.getElementById('wifiSampleRows');
      const count=doc.getElementById('wifiSampleCount');
      if (!body || !count)return;
      body.replaceChildren();
      count.textContent=` · ${samples.length} measured sample${samples.length===1?'':'s'}`;
      if (!samples.length) {
        const row=doc.createElement('tr');
        const cell=doc.createElement('td');cell.setAttribute('colspan','4');
        cell.textContent='No observed samples yet.';
        row.append(cell);body.append(row);return;
      }
      // Newest first, bounded by the same 24-entry RAM history as the charts.
      for(const sample of samples.slice().reverse()) {
        const tr=doc.createElement('tr');
        const columns=[
          new Date(sample.time).toISOString().slice(11,19)+'Z',
          sample.clients===null?'Unknown':String(sample.clients),
          sample.retryDelta===null?'Not comparable':`+${sample.retryDelta.toLocaleString('en-AU')}`,
          sample.note,
        ];
        for(const field of columns){const td=doc.createElement('td');td.textContent=field;tr.append(td);}
        body.append(tr);
      }
    }
    function paint() {
      renderChart('wifiClientsChart','clients','Connected Wi-Fi clients');
      renderChart('wifiRetriesChart','retryDelta','TX retries per observed interval');
      renderLedger();
      const mostRecent=samples.at(-1);
      const retryLabel=mostRecent == null || mostRecent.retryDelta===null?'Awaiting two coherent retry counters':
        `${mostRecent.retryDelta.toLocaleString('en-AU')} additional TX retries since previous sample`;
      const resets=samples.filter(sample=>sample.reset).length;
      const gaps=samples.filter(sample=>sample.gap).length;
      const notes=[resets ? `${resets} counter reset${resets===1?'':'s'}` : '',
        gaps ? `${gaps} incomparable interval${gaps===1?'':'s'}` : ''].filter(Boolean).join(', ');
      const noteText=notes ? ` · ${notes} (excluded from deltas)` : '';
      const capture=running!==null?' · Capturing every 15s while visible':' · Capture stopped';
      msg.textContent = samples.length ? `${samples.length}/${MAX} measured samples · ${retryLabel}${noteText}${capture}`:
        `No samples yet${capture}. Select Start capture to record measured samples.`;
    }
    function record(data) {
      // Initial/background manual radio refreshes do not become an implicit
      // history recorder. The button establishes an explicit capture session.
      if (running===null || doc.hidden===true || !data || typeof data.sampled_at!=='string')return;
      const t=Date.parse(data.sampled_at);
      if (!Number.isFinite(t) || (last && t<=last.time))return;
      const clients=data.client_count;
      const retry=data.tx_retries;
      const interval=last ? t-last.time : null;
      const sameRadio=last && data.state===last.state && data.mode===last.mode &&
        data.channel===last.channel && data.frequency_mhz===last.frequency_mhz;
      const gap=last && (interval>MAX_INTERVAL_MS || !sameRadio);
      const reset=last && !gap && last.retry!==null && retry!==null && retry<last.retry;
      const retryDelta=last && !gap && !reset && retry!==null && last.retry!==null && retry>=last.retry ? retry-last.retry : null;
      const note=!last?'New comparison baseline':
        interval>MAX_INTERVAL_MS?'Sampling gap >45s':
        !sameRadio?'Radio state or configuration changed':
        reset?'TX retry counter reset':
        retryDelta===null?'Retry counters unavailable':'Comparable interval';
      samples.push({ time:t, clients:clients===null?null:clients, retryDelta, reset:Boolean(reset), gap:Boolean(gap), note });
      if(samples.length>MAX)samples.shift();
      last={time:t,retry,state:data.state,mode:data.mode,channel:data.channel,frequency_mhz:data.frequency_mhz};
      paint();
    }
    function unavailable() {
      if(running!==null) {
        stop();paint();
        msg.textContent='Capture stopped: radio source unavailable. Earlier observations remain tab-local.';
      }
    }
    btn.addEventListener('click',()=>{
      if(running!==null) { stop();paint();return; }
      // No persistent sampling, background logs, or automatic remote requests
      // until the user explicitly asks. Only reuses the existing fixed GET.
      last=null;
      running=timers.setInterval(()=>{
        if(doc.hidden!==true)doc.getElementById('reloadWifi').click();
        else {last=null;paint();} // do not bridge hidden-tab gaps
      },15000);
      btn.textContent='Stop capture';
      doc.getElementById('reloadWifi').click();
      paint();
    });
    clear.addEventListener('click',()=>{samples.length=0;last=null;paint();});
    if(typeof doc.addEventListener==='function')doc.addEventListener('visibilitychange',()=>{
      if(doc.hidden===true){last=null;paint();}
    });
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
