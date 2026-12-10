/* CatPlay single-iPhone route experiment, NOT an audio-latency estimator.
 * Media and analysis stay in the browser; the page makes no network requests.
 * No source samples, device IDs, logs or browser storage are retained.
 */
(function (root) {
  'use strict';
  const MAX_CAPTURE_MS = 30000;
  const TONE_SECONDS = 8;
  const TONE_HZ = 660;
  // Normalized quadrature correlation; detection, not latency.
  function toneScore(values, sampleRate) {
    if (!sampleRate || !values.length) return 0;
    const mean=values.reduce((a,b)=>a+b,0)/values.length;
    let e=0,x=0,y=0;
    for(let i=0;i<values.length;i++) {
      const v=values[i]-mean, a=2*Math.PI*TONE_HZ*i/sampleRate;
      e+=v*v;x+=v*Math.cos(a);y+=v*Math.sin(a);
    }
    return e/values.length>1 ? Math.min(1,2*(x*x+y*y)/(e*values.length)):0;
  }
  function makeProbe(doc, options = {}) {
    const nodes = Object.fromEntries([
      'parked', 'environment', 'playBefore', 'beforeChoices', 'requestMic',
      'micStatus', 'micLevel', 'playAfter', 'afterChoices', 'result', 'stop',
      'refreshDevices','inputDevice','outputDevice','sessionType','deviceStatus','routeStatus','trackStatus','sessionStatus','toneDetection',
    ].map(id => [id, doc.getElementById(id)]));
    const media = options.mediaDevices ?? root.navigator?.mediaDevices;
    const Audio = options.AudioContext ?? root.AudioContext ?? root.webkitAudioContext;
    const location = options.location ?? root.location;
    const timers = options.timers ?? root;
    const events = options.events ?? root;
    const secure = options.secure ?? root.isSecureContext;
    const protocolOkay = location?.protocol === 'https:' ||
      (location?.protocol === 'http:' && ['localhost', '127.0.0.1', '[::1]'].includes(location?.hostname));
    const supported = secure === true && protocolOkay && typeof Audio === 'function' &&
      typeof media?.getUserMedia === 'function';
    let mode = 'idle';
    let serial = 0;
    let before = null;
    let mic = null;
    let micContext = null;
    let analyzer = null;
    let meterInterval = null;
    let captureLimit = null;
    let cancelTone = null;
    const contexts = new Set();
    const players=new Map();
    const session=options.audioSession??root.navigator?.audioSession;
    let savedSession=null, baseline=0, baselineCount=0, hits=0, windows=0;
    let refreshGeneration=0;
    const labels=new Map();
    async function refreshDevices() {
      if (!supported || !media.enumerateDevices) return;
      const own=++refreshGeneration;
      try {
        const list=await media.enumerateDevices();
        if(own!==refreshGeneration)return;
        labels.clear();
        const counts={audioinput:0,audiooutput:0};
        for(const [node,kind] of [[nodes.inputDevice,'audioinput'],[nodes.outputDevice,'audiooutput']]){
          const previous=node.value;
          node.replaceChildren();
          const add=(id,label)=>{const o=doc.createElement('option');o.value=id;o.textContent=label;node.append(o);};
          add('','System default');
          const choices=list.filter(d=>d.kind===kind&&d.deviceId);
          counts[kind]=choices.length;
          choices.forEach((d,i)=>{const label=d.label||kind+' '+(i+1);labels.set(d.deviceId,label);add(d.deviceId,label);});
          if(choices.some(d=>d.deviceId===previous))node.value=previous;
        }
        nodes.deviceStatus.textContent=counts.audioinput||counts.audiooutput
          ? 'Device list refreshed ('+counts.audioinput+' input / '+counts.audiooutput+' output choices); labels may require permission.'
          : 'Device list refreshed; browser default only. Device labels may require permission.';
      } catch {nodes.deviceStatus.textContent='Device enumeration failed.';}
    }
    function applySession(){
      const requested=nodes.sessionType.value;
      if(requested){
        if(!session)throw Error('AudioSession unsupported');
        if(savedSession===null)savedSession=session.type;
        session.type=requested;
      }
      nodes.sessionStatus.textContent='Reported session: '+(session?.type||'unavailable')+' / '+(session?.state||'unknown');
    }
    function restoreSession(){
      if(savedSession!==null){try{session.type=savedSession;}catch{}savedSession=null;}
    }
    function releasePlayer(ctx){
      const p=players.get(ctx);if(!p)return;
      players.delete(ctx);
      try{p.pause();for(const t of p.srcObject?.getTracks?.()||[])t.stop();p.srcObject=null;}catch{}
    }
    async function outputDestination(ctx,generation){
      const id=nodes.outputDevice.value;
      if(!id){nodes.routeStatus.textContent='Default output; physical route unverified.';return ctx.destination;}
      const label=labels.get(id)||'selected device';
      if(typeof ctx.setSinkId==='function'){
        await deadline(ctx.setSinkId(id),3500);
        if(serial!==generation)throw Error('Stopped');
        nodes.routeStatus.textContent='AudioContext selected '+label+'; verify by listening.';
        return ctx.destination;
      }
      const player=doc.createElement('audio');
      if(typeof player.setSinkId!=='function'||typeof ctx.createMediaStreamDestination!=='function')throw Error('Explicit output selection unavailable');
      const dest=ctx.createMediaStreamDestination();
      players.set(ctx,player);
      player.srcObject=dest.stream;
      const select=Promise.resolve(player.setSinkId(id));
      const play=Promise.resolve().then(()=>serial===generation?player.play():Promise.reject(Error("Stopped")));
      await deadline(Promise.all([select,play]),3500);
      if(serial!==generation){releasePlayer(ctx);throw Error('Stopped');}
      nodes.routeStatus.textContent='Media element selected '+label+'; verify by listening.';
      return dest;
    }

    function status(message) { nodes.result.textContent = message; }
    function update() {
      const parked = supported && nodes.parked.checked;
      nodes.playBefore.disabled = !parked || mode !== 'idle';
      nodes.beforeChoices.disabled = mode !== 'beforeResult';
      nodes.requestMic.disabled = !parked || mode !== 'beforeCar';
      nodes.playAfter.disabled = !parked || mode !== 'micReady';
      nodes.afterChoices.disabled = mode !== 'afterResult';
      for(const n of [nodes.inputDevice,nodes.outputDevice,nodes.sessionType,nodes.refreshDevices])n.disabled=!parked||!['idle','beforeCar','finished','failed'].includes(mode);
    }
    function closeContext(ctx) {
      if (!ctx) return;
      releasePlayer(ctx);
      contexts.delete(ctx);
      try { const promise = ctx.close(); promise?.catch?.(() => {}); } catch { /* already closed */ }
    }
    function stopMedia() {
      if (captureLimit !== null) timers.clearTimeout(captureLimit);
      if (meterInterval !== null) timers.clearInterval(meterInterval);
      captureLimit = null; meterInterval = null;
      nodes.micLevel.value = 0;
      analyzer = null;
      if (mic) {
        for (const track of mic.getTracks()) {
          try { track.stop(); } catch { /* already stopped */ }
        }
      }
      mic = null;
      closeContext(micContext);
      micContext = null;
      for (const ctx of contexts) closeContext(ctx);
      restoreSession();
    }
    function stop(reason = 'Stopped. No microphone stream or active audio contexts retained.') {
      serial++;
      if (cancelTone) {const cancel = cancelTone;cancelTone = null;cancel();}
      stopMedia();
      mode = 'idle'; before = null;
      nodes.parked.checked = false;
      nodes.micStatus.textContent = 'Microphone not requested.';
      void refreshDevices();
      status(reason);
      update();
    }
    function makeContext() {
      const ctx = new Audio();
      contexts.add(ctx);
      return ctx;
    }
    function deadline(promise, milliseconds) {
      let timer;
      return Promise.race([promise, new Promise((_, reject) => {
        timer = timers.setTimeout(() => reject(Error('Audio activation timed out')), milliseconds);
      })]).finally(() => timers.clearTimeout(timer));
    }
    async function tone(ctx, generation) {
      const activation=ctx.state==='suspended'?deadline(ctx.resume(),3500):Promise.resolve();
      const [,destination]=await Promise.all([activation,outputDestination(ctx,generation)]);
      if (serial !== generation) return false;
      const oscillator = ctx.createOscillator();
      const gain = ctx.createGain();
      oscillator.type = 'sine';
      oscillator.frequency.value = TONE_HZ;
      oscillator.connect(gain);
      gain.connect(destination);
      const t = ctx.currentTime;
      gain.gain.setValueAtTime(0, t);
      gain.gain.linearRampToValueAtTime(0.045, t + 0.025);
      gain.gain.setValueAtTime(0.045, t + TONE_SECONDS - 0.035);
      gain.gain.linearRampToValueAtTime(0, t + TONE_SECONDS);
      return await new Promise(resolve => {
        let finished = false;
        let deadline = null;
        const finish = ok => {
          if (finished) return;
          finished = true;
          if (deadline !== null) timers.clearTimeout(deadline);
          cancelTone = null;
          oscillator.onended = null;
          try {oscillator.disconnect();gain.disconnect();} catch { /* disposed */ }
          resolve(ok);
        };
        cancelTone = () => {
          try {oscillator.stop();} catch { /* already stopped */ }
          finish(false);
        };
        oscillator.onended = () => finish(true);
        deadline = timers.setTimeout(() => cancelTone?.(), 11000);
        try {
          oscillator.start(t);
          oscillator.stop(t + TONE_SECONDS);
        } catch {
          finish(false);
        }
      });
    }
    async function playBefore() {
      if (!supported || !nodes.parked.checked || mode !== 'idle') return;
      const own = ++serial;
      mode = 'playingBefore'; update();
      status('Playing an eight-second, quiet tone. Listen for the source.');
      let ctx;
      try {
        applySession();
        ctx = makeContext();
        if (!(await tone(ctx, own))) throw Error('Tone interrupted');
        if (serial !== own) return;
        mode = 'beforeResult';
        status('Where did the first tone come from? Choose an observation above.');
      } catch(err) {
        if (serial === own) {mode = 'failed';status('Audio playback unavailable or interrupted. Stop to reset.');nodes.routeStatus.textContent=err.message;}
      } finally {closeContext(ctx);if(serial===own)restoreSession();update();}
    }
    function reportBefore(value) {
      if (mode !== 'beforeResult') return;
      before = value;
      mode = value === 'car' ? 'beforeCar' : 'finished';
      status(value === 'car'
        ? 'Car speakers reported. Next: ask permission; a route change may occur.'
        : 'Car-speaker playback was not confirmed. Stop here; microphone access is unnecessary.');
      update();
    }
    async function requestMic() {
      if (!supported || !nodes.parked.checked || mode !== 'beforeCar') return;
      const own = ++serial;
      mode = 'requesting';update();
      nodes.micStatus.textContent = 'Awaiting microphone permission. Audio may reroute.';
      let stream;
      try {
        // On iOS an AudioContext must be resumed in the ORIGINAL click
        // activation, not after an asynchronous microphone permission sheet.
        // Start both APIs before the first await. Neither records to storage.
        applySession();
        const ctx = makeContext();
        micContext = ctx;
        // Observe rejection IMMEDIATELY. If permission takes a long time,
        // an early resume() rejection must never become unhandled.
        const activation = Promise.resolve(ctx.state === 'suspended' ? ctx.resume() : undefined)
          .then(() => true, () => false);
        const requested = media.getUserMedia({audio:{echoCancellation:false,noiseSuppression:false,
          autoGainControl:false,...(nodes.inputDevice.value?{deviceId:{exact:nodes.inputDevice.value}}:{})},video:false});
        stream = await requested;
        if (serial !== own || doc.hidden || !nodes.parked.checked) {
          for (const track of stream.getTracks()) track.stop();
          return;
        }
        const tracks = stream.getAudioTracks();
        if (tracks.length === 0 || tracks.some(track => track.readyState === 'ended'))
          throw Error('No active microphone track');
        mic = stream;
        // Register BEFORE waiting for audio activation. WebKit may end a
        // capture track while resume() is still pending. No stale micReady.
        for (const track of tracks) {
          track.addEventListener?.('ended', () => {
            if (mic === stream && serial === own && mode === 'requesting')
              stop('Microphone ended during audio activation. No route result inferred.');
            else if (mic === stream && (mode === 'micReady' || mode === 'playingAfter'))
              stop('Microphone track ended. No route result inferred.');
          }, {once:true});
        }
        // Start privacy timer immediately on stream acquisition, even if
        // WebKit stalls a resumed audio context after the permission sheet.
        captureLimit = timers.setTimeout(() => {
          stop('Microphone access automatically stopped after 30 seconds. Stop/reset to retry.');
        }, MAX_CAPTURE_MS);
        if (!(await deadline(activation, 3500))) throw Error('Audio activation failed');
        if (serial !== own) return;
        if (tracks.some(track => track.readyState === 'ended'))
          throw Error('Microphone track ended during audio activation');
        const source = ctx.createMediaStreamSource(stream);
        analyzer = ctx.createAnalyser();
        analyzer.fftSize = 2048;
        const track=tracks[0], settings=track.getSettings?.()||{};
        nodes.trackStatus.textContent='Input: '+(track.label||labels.get(settings.deviceId)||'unknown')+
          (settings.deviceId ? ' (browser-reported device ID available)' : '')+
          '; rate '+(settings.sampleRate||'unknown')+'; EC '+(settings.echoCancellation??'unknown')+
          '; NS '+(settings.noiseSuppression??'unknown')+'; AGC '+(settings.autoGainControl??'unknown');
        baseline=0;baselineCount=0;hits=0;windows=0;
        nodes.toneDetection.textContent='Waiting for baseline.';
        source.connect(analyzer); // NOT connected to speakers; prevents feedback.
        const values = new Uint8Array(analyzer.fftSize);
        meterInterval = timers.setInterval(() => {
          if (!analyzer || !['micReady','playingAfter'].includes(mode)) return;
          analyzer.getByteTimeDomainData(values);
          let sum = 0;
          for (const value of values) {const v = (value - 128) / 128;sum += v * v;}
          nodes.micLevel.value = Math.min(100, Math.round(Math.sqrt(sum / values.length) * 300));
          const score=toneScore(values,ctx.sampleRate);
          if(mode==='micReady'){baseline=Math.max(baseline,score);baselineCount++;}
          else{windows++;if(score>Math.max(0.3,baseline+0.15))hits++;
            nodes.toneDetection.textContent='Matching windows: '+hits+' / '+windows;}
        }, 150);
        if (serial !== own || tracks.some(track => track.readyState === 'ended'))
          throw Error('Microphone no longer active');
        mode = 'micReady';
        nodes.micStatus.textContent = 'Microphone active; browser-reported input above. No recording retained.';
        status('Now play again while microphone access is active. Stop if radio/calls/Siri are interrupted.');
      } catch {
        // getUserMedia may have succeeded but supplied zero usable audio
        // tracks. If it wasn't assigned to mic yet, stop its tracks here.
        // This is also safe when Stop already disposed the same stream.
        if (stream) {
          for (const track of stream.getTracks()) {
            try {track.stop();} catch { /* already stopped */ }
          }
        }
        if (serial === own) {
          mode = 'failed';stopMedia();
          nodes.micStatus.textContent = 'Microphone permission or audio setup failed. Nothing retained.';
          status('Microphone access failed or was denied. Stop/reset; do not infer a latency result.');
        }
      } finally {update();}
    }
    async function playAfter() {
      if (!mic || !micContext || mode !== 'micReady' || !nodes.parked.checked) return;
      if (!mic.getAudioTracks().length || mic.getAudioTracks().some(track => track.readyState === 'ended')) {
        stop('Microphone is no longer active; no duplex route result inferred.');
        return;
      }
      const own = ++serial;
      mode = 'playingAfter';update();
      status('Playing an eight-second, quiet tone while microphone capture is open.');
      let heard = false;
      try {heard = await tone(micContext, own);} catch(err) {if(serial===own)nodes.routeStatus.textContent=err.message;}
      if (serial !== own) return;
      const live = mic?.getAudioTracks().length > 0 &&
        mic.getAudioTracks().every(track => track.readyState !== 'ended');
      nodes.toneDetection.textContent=baselineCount<2?'Inconclusive: insufficient baseline.':hits>=3?'Matching tone detected ('+hits+'/'+windows+' windows); not latency.':'No reliable matching tone ('+hits+'/'+windows+' windows).';
      stopMedia(); // Release microphone as soon as the tone finishes.
      nodes.micStatus.textContent = 'Microphone released; no recording was kept.';
      void refreshDevices();
      if (heard && live) {
        mode = 'afterResult';status('Where was the second tone heard? Select an observation.');
      } else {mode = 'failed';status('Second tone failed or was interrupted. No result inferred.');}
      update();
    }
    function reportAfter(value) {
      if (mode !== 'afterResult' || before !== 'car') return;
      mode = 'finished';
      if (value === 'car') status('Candidate: car-speaker output remained audible with microphone active (manual observation only). The microphone SOURCE is still unknown. No latency measured.');
      else if (value === 'phone') status('Possible routing disruption: tone moved to iPhone while microphone was active (manual observation). Do not attempt closed-loop CarPlay calibration yet.');
      else status('Inconclusive audio routing. Do not attempt closed-loop CarPlay calibration yet.');
      update();
    }
    nodes.refreshDevices.addEventListener('click',()=>{void refreshDevices();});
    media?.addEventListener?.('devicechange',()=>{if(mode==='idle'||mode==='beforeCar')void refreshDevices();});
    nodes.parked.addEventListener('change', () => {if (!nodes.parked.checked)stop();else {update();void refreshDevices();}});
    nodes.playBefore.addEventListener('click', () => {void playBefore();});
    nodes.requestMic.addEventListener('click', () => {void requestMic();});
    nodes.playAfter.addEventListener('click', () => {void playAfter();});
    nodes.stop.addEventListener('click', () => stop());
    for (const element of doc.querySelectorAll('[data-before]'))
      element.addEventListener('click', () => reportBefore(element.getAttribute('data-before')));
    for (const element of doc.querySelectorAll('[data-after]'))
      element.addEventListener('click', () => reportAfter(element.getAttribute('data-after')));
    doc.addEventListener('visibilitychange', () => {
      if (doc.hidden) stop('Tab hidden; all audio resources released. Test reset.');
    });
    events.addEventListener?.('pagehide', () => stop('Page hidden; all audio resources released.'));
    nodes.environment.textContent = supported
      ? 'Secure origin and Web Audio/microphone APIs available. This does NOT prove CarPlay routing.'
      : 'Unavailable: serve this page over trusted HTTPS or phone-local localhost, in a browser supporting Web Audio and microphone permission.';
    status('No test performed. Nothing is playing or recording.');
    update();
    return {playBefore,reportBefore,requestMic,playAfter,reportAfter,stop,getMode:()=>mode,isSupported:()=>supported};
  }
  const api = {makeProbe,toneScore};
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlayLatencyRouteProbe = api;
  if (typeof document !== 'undefined' && document.getElementById('playBefore')) makeProbe(document);
})(typeof window === 'undefined' ? globalThis : window);
