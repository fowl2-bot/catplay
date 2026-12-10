'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const {makeProbe,toneScore}=require('./tools/latency-route-probe.js');

const flush=()=>new Promise(resolve=>setImmediate(resolve));
const makeHarness=(overrides={})=>{
  const controls=new Map();
  class Control {
    constructor(id){this.id=id;this.disabled=false;this.checked=false;this.hidden=false;
      this.textContent='';this.value='';this.callbacks=new Map();this.attributes={};this.children=[];}
    addEventListener(event,fn){this.callbacks.set(event,fn);}
    click(){if(!this.disabled)this.callbacks.get('click')?.();}
    change(){this.callbacks.get('change')?.();}
    getAttribute(name){return this.attributes[name];}
    replaceChildren(){this.children=[];this.value='';}
    append(option){this.children.push(option);if(this.children.length===1)this.value=option.value;}
  }
  const before=['car','phone','unknown'].map(value=>{const el=new Control('before-'+value);el.attributes['data-before']=value;return el;});
  const after=['car','phone','unknown'].map(value=>{const el=new Control('after-'+value);el.attributes['data-after']=value;return el;});
  const doc={hidden:false,events:new Map(),getElementById(id){if(!controls.has(id))controls.set(id,new Control(id));return controls.get(id);},
    querySelectorAll(sel){return sel==='[data-before]'?before:sel==='[data-after]'?after:[];},
    addEventListener(type,fn){this.events.set(type,fn);},toggleHidden(value){this.hidden=value;this.events.get('visibilitychange')?.();},};
  const events=new Map();const windowEvents={addEventListener(type,fn){events.set(type,fn);},trigger(type){events.get(type)?.();}};
  const contexts=[],tracks=[],streams=[];
  class FakeTrack {constructor(){this.stopped=false;this.readyState='live';this.handlers=[];}
    stop(){this.stopped=true;this.readyState='ended';}
    getSettings(){return overrides.trackSettings??{};}
    addEventListener(type,fn){if(type==='ended')this.handlers.push(fn);}
    end(){this.readyState='ended';for(const fn of this.handlers)fn();}}
  function makeStream(){const track=new FakeTrack();tracks.push(track);
    const stream={getTracks:()=>[track],getAudioTracks:()=>[track]};streams.push(stream);return stream;}
  class AudioContext {
    constructor(){this.closed=false;this.currentTime=0;this.sampleRate=48000;this.destination={};this.state=overrides.audioState??'running';this.resumeCount=0;this.oscillators=[];contexts.push(this);
      if(overrides.contextSink)this.setSinkId=id=>{overrides.sinkCalls.push(id);return Promise.resolve();};}
    async resume(){this.resumeCount++;
      if(overrides.hangMicResume && contexts.indexOf(this)===1)return new Promise(()=>{});
      if(overrides.deferMicResume && contexts.indexOf(this)===1)await overrides.deferMicResume();
      if(overrides.rejectMicResume && contexts.indexOf(this)===1)throw Error('audio activation rejected');
      this.state='running';}
    close(){this.closed=true;return Promise.resolve();}
    createOscillator(){const context=this;const o={type:'',frequency:{value:0},onended:null,starts:0,stops:0,
      connect(){},disconnect(){},start(){this.starts++;},stop(){this.stops++;if(!overrides.holdDuplexTone||contexts.indexOf(context)!==1)setImmediate(()=>this.onended?.());}};
      this.oscillators.push(o);return o;}
    createGain(){return {gain:{setValueAtTime(){},linearRampToValueAtTime(){}},connect(){},disconnect(){}};}
    createMediaStreamSource(){return {connect(){}};}
    createMediaStreamDestination(){if(!overrides.elementSink)throw Error('unexpected media destination');return {stream:{getTracks:()=>[]}};}
    createAnalyser(){return {fftSize:256,getByteTimeDomainData(value){
      if(overrides.toneActive?.())for(let i=0;i<value.length;i++)value[i]=Math.round(128+20*Math.sin(2*Math.PI*660*i/48000));
      else value.fill(130);
    }};}
  }
  let micRequests=[];
  const mediaDevices={getUserMedia(config){micRequests.push(config);return Promise.resolve(makeStream());},
    ...(overrides.devices?{enumerateDevices:()=>Promise.resolve(overrides.devices)}:{}),...overrides.mediaDevices};
  const sinkCalls=overrides.sinkCalls??[];
  const players=[];
  doc.createElement=tag=>{
    if(tag==='option')return {value:'',textContent:''};
    const player={srcObject:null,paused:true,setSinkId(id){sinkCalls.push(id);return Promise.resolve();},
      play(){this.paused=false;return Promise.resolve();},pause(){this.paused=true;}};players.push(player);return player;
  };
  const timers={timeouts:new Map(),intervals:new Map(),next:0,
    setTimeout(fn,ms){const id=++this.next;this.timeouts.set(id,{fn,ms});return id;},
    clearTimeout(id){this.timeouts.delete(id);},
    setInterval(fn,ms){const id=++this.next;this.intervals.set(id,{fn,ms});return id;},
    clearInterval(id){this.intervals.delete(id);},
    fireTimeout(ms){for(const [id,x] of this.timeouts){if(x.ms===ms){this.timeouts.delete(id);x.fn();return true;}}return false;},
    tickInterval(){for(const x of this.intervals.values())x.fn();},};
  const opts={secure:true,location:{protocol:'https:',hostname:'example.local'},AudioContext,
    mediaDevices,timers,events:windowEvents,...overrides};
  const probe=makeProbe(doc,opts);
  return {doc,controls,before,after,events:windowEvents,probe,timers,contexts,tracks,streams,micRequests,mediaDevices,sinkCalls,players,
    node:id=>doc.getElementById(id),park(){const n=doc.getElementById('parked');n.checked=true;n.change();},
    reportBefore:value=>before.find(x=>x.getAttribute('data-before')===value).click(),
    reportAfter:value=>after.find(x=>x.getAttribute('data-after')===value).click()};
};

async function baseline(h){h.park();await h.probe.playBefore();h.reportBefore('car');}

test('initial load never plays, records, stores or starts media; explicit parked opt-in required',async()=>{
  const h=makeHarness();
  assert.equal(h.probe.isSupported(),true);
  assert.equal(h.node('playBefore').disabled,true);
  assert.equal(h.node('requestMic').disabled,true);
  assert.equal(h.node('playAfter').disabled,true);
  assert.equal(h.contexts.length,0);
  assert.equal(h.micRequests.length,0);
  await h.probe.playBefore();await h.probe.requestMic();
  assert.equal(h.contexts.length,0);assert.equal(h.micRequests.length,0);
  h.park();assert.equal(h.node('playBefore').disabled,false);
});

test('reject insecure, file, unsupported media, even if parked',async()=>{
  const setups=[{secure:false},{location:{protocol:'file:',hostname:''}},
    {location:{protocol:'http:',hostname:'192.168.50.1'}},{AudioContext:null},{mediaDevices:{}}];
  for(const o of setups){const h=makeHarness(o);h.park();
    assert.equal(h.probe.isSupported(),false,JSON.stringify(o));
    assert.equal(h.node('playBefore').disabled,true);
    assert.match(h.node('environment').textContent,/Unavailable/);
    await h.probe.playBefore();assert.equal(h.contexts.length,0);}
});

test('baseline tone starts only after tap, routes are manual, no mic after non-car result',async()=>{
  const h=makeHarness();h.park();
  await h.probe.playBefore();
  assert.equal(h.probe.getMode(),'beforeResult');
  assert.equal(h.node('beforeChoices').disabled,false);
  assert.equal(h.node('requestMic').disabled,true);
  assert.equal(h.contexts.length,1);
  assert.equal(h.contexts[0].oscillators[0].frequency.value,660);
  assert.equal(h.contexts[0].oscillators[0].starts,1);
  assert.equal(h.contexts[0].closed,true);
  h.reportBefore('phone');
  assert.equal(h.probe.getMode(),'finished');
  assert.equal(h.node('requestMic').disabled,true);
  assert.match(h.node('result').textContent,/not confirmed/);
  assert.equal(h.micRequests.length,0);
});

test('mic capture uses requested DSP-off constraints, shows live level only, and disposes after second tone',async()=>{
  const h=makeHarness();await baseline(h);
  assert.equal(h.node('requestMic').disabled,false);
  await h.probe.requestMic();
  assert.equal(h.probe.getMode(),'micReady');
  assert.equal(h.micRequests.length,1);
  assert.deepEqual(h.micRequests[0],{audio:{echoCancellation:false,noiseSuppression:false,autoGainControl:false},video:false});
  assert.equal(h.node('playAfter').disabled,false);
  assert.equal(h.timers.intervals.size,1);
  h.timers.tickInterval();
  assert.ok(h.node('micLevel').value>0);
  await h.probe.playAfter();
  assert.equal(h.probe.getMode(),'afterResult');
  assert.equal(h.node('afterChoices').disabled,false);
  assert.equal(h.timers.intervals.size,0);
  assert.equal(h.timers.timeouts.size,0);
  assert.equal(h.node('micLevel').value,0);
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.contexts.every(c=>c.closed),true);
  h.reportAfter('car');
  assert.match(h.node('result').textContent,/Candidate/);
  assert.match(h.node('result').textContent,/SOURCE is still unknown/);
  assert.equal(h.probe.getMode(),'finished');
});

test('observed route moving to phone never reports measured latency',async()=>{
  const h=makeHarness();await baseline(h);
  await h.probe.requestMic();await h.probe.playAfter();
  h.reportAfter('phone');
  assert.match(h.node('result').textContent,/Possible routing disruption/);
  assert.match(h.node('result').textContent,/manual observation/);
  assert.equal(h.tracks[0].stopped,true);
});

test('microphone permission rejection fails closed without leaving contexts',async()=>{
  const h=makeHarness({mediaDevices:{getUserMedia(){return Promise.reject(Error('Permission denied'));}}});
  await baseline(h);await h.probe.requestMic();
  assert.equal(h.probe.getMode(),'failed');
  assert.equal(h.node('playAfter').disabled,true);
  assert.equal(h.contexts.every(c=>c.closed),true);
  assert.match(h.node('result').textContent,/denied/);
});

test('Stop while permission dialog unresolved fences late granted track',async()=>{
  let grant;const mediaDevices={getUserMedia(){return new Promise(resolve=>{grant=resolve;});}};
  const h=makeHarness({mediaDevices});await baseline(h);
  const promise=h.probe.requestMic();
  assert.equal(h.probe.getMode(),'requesting');
  h.node('stop').click();
  assert.equal(h.probe.getMode(),'idle');
  assert.equal(h.node('parked').checked,false);
  assert.equal(h.node('playAfter').disabled,true);
  const track={stopped:false,stop(){this.stopped=true;}};
  grant({getTracks:()=>[track]});await promise;
  assert.equal(track.stopped,true);
  assert.equal(h.contexts.length,2,'mic AudioContext was created within original user activation');
  assert.equal(h.contexts.every(c=>c.closed),true,'cancel closes context created before the permission sheet');
  assert.equal(h.probe.getMode(),'idle');
});

test('tab hide and pagehide stop current mic, all timers, even during a pending tone',async()=>{
  const h=makeHarness();await baseline(h);await h.probe.requestMic();
  h.doc.toggleHidden(true);
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.probe.getMode(),'idle');
  assert.equal(h.timers.intervals.size,0);
  assert.equal(h.timers.timeouts.size,0);
  h.doc.toggleHidden(false);
  await baseline(h);await h.probe.requestMic();
  h.events.trigger('pagehide');
  assert.equal(h.tracks[1].stopped,true);
  assert.equal(h.probe.getMode(),'idle');
});

test('capture has 30s timeout and no replay or inferred route on expiry',async()=>{
  const h=makeHarness();await baseline(h);await h.probe.requestMic();
  assert.ok(h.timers.fireTimeout(30000));
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.probe.getMode(),'idle');
  assert.match(h.node('result').textContent,/automatically stopped/);
  assert.equal(h.micRequests.length,1);
});

test('track termination while microphone active stops everything',async()=>{
  const h=makeHarness();await baseline(h);await h.probe.requestMic();
  h.tracks[0].end();
  assert.equal(h.probe.getMode(),'idle');
  assert.equal(h.tracks[0].stopped,true);
});

test('microphone data is never serialized or transmitted by source module',()=>{
  const fs=require('node:fs');
  const s=fs.readFileSync(require.resolve('./tools/latency-route-probe.js'),'utf8');
  assert.doesNotMatch(s,/\bfetch\s*\(|XMLHttpRequest|WebSocket|sendBeacon|localStorage|sessionStorage|indexedDB|MediaRecorder|console\./);
  const html=fs.readFileSync(require.resolve('./tools/latency-route-probe.html'),'utf8');
  assert.match(html,/connect-src 'none'/);
  assert.match(html,/script-src 'self'/);
  assert.doesNotMatch(html,/<script(?![^>]*src=)/);
});


test('iOS user activation: mic AudioContext resumes before async permission request',async()=>{
  let h;
  const mediaDevices={getUserMedia(){
    assert.equal(h.contexts.length,2);
    assert.equal(h.contexts[1].resumeCount,1,'resume must happen before permission await');
    const track={stopped:false,stop(){this.stopped=true;},addEventListener(){}};
    return Promise.resolve({getTracks:()=>[track],getAudioTracks:()=>[track]});
  }};
  h=makeHarness({audioState:'suspended',mediaDevices});
  await baseline(h);
  assert.equal(h.contexts[0].resumeCount,1,'initial oscillator starts in a user activation');
  await h.probe.requestMic();
  assert.equal(h.probe.getMode(),'micReady');
  h.probe.stop();
  assert.equal(h.contexts.every(c=>c.closed),true);
});


test('WebKit AudioContext resume stall after microphone permission times out and stops captured tracks',async()=>{
  const h=makeHarness({audioState:'suspended',hangMicResume:true});
  await baseline(h);
  const pending=h.probe.requestMic();
  await flush();
  assert.equal(h.probe.getMode(),'requesting');
  assert.equal(h.tracks.length,1);
  assert.equal(h.tracks[0].stopped,false);
  assert.ok(h.timers.fireTimeout(3500),'audio resume deadline exists');
  await pending;
  assert.equal(h.probe.getMode(),'failed');
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.contexts.every(c=>c.closed),true);
  assert.equal(h.timers.timeouts.size,0);
  assert.equal(h.timers.intervals.size,0);
  assert.match(h.node('result').textContent,/failed or was denied/);
});


test('Stop immediately during a playing tone cancels oscillator and ignores late onended',async()=>{
  const h=makeHarness();h.park();
  const playing=h.probe.playBefore();
  assert.equal(h.probe.getMode(),'playingBefore');
  assert.equal(h.contexts.length,1);
  h.node('stop').click();
  await playing;
  await flush();
  assert.equal(h.probe.getMode(),'idle');
  assert.equal(h.node('beforeChoices').disabled,true);
  assert.equal(h.contexts[0].closed,true);
  assert.match(h.node('result').textContent,/Stopped/);
  assert.equal(h.micRequests.length,0);
  assert.equal(h.timers.timeouts.size,0);
});


test('review regression: microphone track ends while AudioContext activation pending: never micReady',async()=>{
  let resume;
  const gate=new Promise(resolve=>{resume=resolve;});
  const h=makeHarness({audioState:'suspended',deferMicResume:()=>gate});
  await baseline(h);
  const pending=h.probe.requestMic();
  await flush();
  assert.equal(h.probe.getMode(),'requesting');
  assert.equal(h.tracks.length,1);
  h.tracks[0].end();
  assert.equal(h.probe.getMode(),'idle', 'early ended listener must cancel pending activation');
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.node('playAfter').disabled,true);
  assert.equal(h.contexts[1].closed,true);
  resume();
  await pending;
  assert.equal(h.probe.getMode(),'idle');
  assert.equal(h.timers.timeouts.size,0);
  assert.equal(h.timers.intervals.size,0);
  assert.doesNotMatch(h.node('result').textContent,/Candidate|micReady|latency measured/);
});

test('ended readyState without ended event cannot pass activation or produce a false route result',async()=>{
  let resume;
  const gate=new Promise(resolve=>{resume=resolve;});
  const h=makeHarness({audioState:'suspended',deferMicResume:()=>gate});
  await baseline(h);
  const pending=h.probe.requestMic();
  await flush();
  assert.equal(h.probe.getMode(),'requesting');
  h.tracks[0].readyState='ended'; // Simulate browser missing ended event.
  resume();
  await pending;
  assert.equal(h.probe.getMode(),'failed');
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.node('playAfter').disabled,true);
  assert.equal(h.contexts.every(c=>c.closed),true);
});

test('immediate AudioContext resume rejection during delayed microphone permission cannot leak rejection',async()=>{
  let grant;
  const mediaDevices={getUserMedia(){return new Promise(resolve=>{grant=resolve;});}};
  const h=makeHarness({mediaDevices,audioState:'suspended',rejectMicResume:true});
  await baseline(h);
  const pending=h.probe.requestMic();
  await flush(); // rejection happens before getUserMedia permission resolves
  assert.equal(h.probe.getMode(),'requesting');
  const track={readyState:'live',stopped:false,stop(){this.readyState='ended';this.stopped=true;},addEventListener(){}};
  grant({getTracks:()=>[track],getAudioTracks:()=>[track]});
  await pending;
  assert.equal(h.probe.getMode(),'failed');
  assert.equal(track.stopped,true);
  assert.equal(h.contexts.every(c=>c.closed),true);
  assert.equal(h.node('playAfter').disabled,true);
});

test('a stream without any live microphone track fails closed and releases all obtained tracks',async()=>{
  const track={readyState:'live',stopped:false,stop(){this.readyState='ended';this.stopped=true;}};
  const mediaDevices={getUserMedia(){return Promise.resolve({getTracks:()=>[track],getAudioTracks:()=>[]});}};
  const h=makeHarness({mediaDevices});
  await baseline(h);
  await h.probe.requestMic();
  assert.equal(h.probe.getMode(),'failed');
  assert.equal(track.stopped,true);
  assert.equal(h.node('playAfter').disabled,true);
  assert.equal(h.contexts.every(c=>c.closed),true);
});

test('exact input constraint and reported track settings; session restored on stop',async()=>{
  const audioSession={type:'auto',state:'active'};
  const h=makeHarness({audioSession,trackSettings:{deviceId:'iphone-mic',sampleRate:48000,echoCancellation:false,noiseSuppression:false,autoGainControl:false}});await baseline(h);
  h.node('inputDevice').value='iphone-mic';
  h.node('sessionType').value='play-and-record';
  await h.probe.requestMic();
  assert.deepEqual(h.micRequests[0].audio.deviceId,{exact:'iphone-mic'});
  assert.match(h.node('trackStatus').textContent,/rate 48000; EC false; NS false; AGC false/);
  assert.equal(audioSession.type,'play-and-record');
  h.probe.stop();
  assert.equal(audioSession.type,'auto');
});

test('device enumeration exposes selectable input/output choices without retaining IDs elsewhere',async()=>{
  const h=makeHarness({devices:[
    {kind:'audioinput',deviceId:'phone-mic',label:'Phone microphone'},
    {kind:'audioinput',deviceId:'car-mic',label:'CarPlay input'},
    {kind:'audiooutput',deviceId:'car-out',label:'CarPlay output'},
  ]});
  h.park();await flush();
  assert.deepEqual(h.node('inputDevice').children.map(o=>o.value),['','phone-mic','car-mic']);
  assert.deepEqual(h.node('outputDevice').children.map(o=>o.value),['','car-out']);
  assert.match(h.node('deviceStatus').textContent,/2 input \/ 1 output choices/);
  h.node('inputDevice').value='car-mic';h.node('refreshDevices').click();await flush();
  assert.equal(h.node('inputDevice').value,'car-mic','refresh preserves a still-available choice');
  assert.equal(h.node('deviceStatus').textContent.includes('CarPlay input'),false,'device IDs/labels are only shown in selection UI');
});

test('selected output uses AudioContext sink API and reports API selection, not physical routing',async()=>{
  const sinkCalls=[];const h=makeHarness({contextSink:true,sinkCalls,
    devices:[{kind:'audiooutput',deviceId:'car-out',label:'CarPlay output'}]});
  h.park();await flush();h.node('outputDevice').value='car-out';
  await h.probe.playBefore();
  assert.deepEqual(sinkCalls,['car-out']);
  assert.match(h.node('routeStatus').textContent,/AudioContext selected CarPlay output/);
  assert.match(h.node('routeStatus').textContent,/verify by listening/);
  assert.equal(h.contexts[0].closed,true);
});

test('selected output falls back to a media element sink and releases its stream',async()=>{
  const sinkCalls=[];const h=makeHarness({elementSink:true,sinkCalls,
    devices:[{kind:'audiooutput',deviceId:'car-out',label:'CarPlay output'}]});
  h.park();await flush();h.node('outputDevice').value='car-out';
  await h.probe.playBefore();
  assert.deepEqual(sinkCalls,['car-out']);
  assert.match(h.node('routeStatus').textContent,/Media element selected CarPlay output/);
  assert.equal(h.players[0].paused,true);
  assert.equal(h.players[0].srcObject,null);
});

test('duplex tone correlation reports matching windows while capture remains local and bounded',async()=>{
  let toneActive=false;
  const h=makeHarness({toneActive:()=>toneActive,holdDuplexTone:true});await baseline(h);
  await h.probe.requestMic();h.timers.tickInterval();h.timers.tickInterval();
  const pending=h.probe.playAfter();
  await Promise.resolve();await Promise.resolve();
  assert.equal(h.probe.getMode(),'playingAfter');
  toneActive=true;
  h.timers.tickInterval();h.timers.tickInterval();h.timers.tickInterval();
  h.contexts[1].oscillators[0].onended();
  await pending;
  assert.match(h.node('toneDetection').textContent,/Matching tone detected \(3\/3 windows\); not latency/);
  assert.equal(h.tracks[0].stopped,true);
  assert.equal(h.timers.timeouts.size,0);
  assert.equal(h.timers.intervals.size,0);
});

test('tone correlation distinguishes target from other frequencies and DC',()=>{
  const sine=f=>Uint8Array.from({length:2048},(_,i)=>Math.round(128+20*Math.sin(2*Math.PI*f*i/48000)));
  assert.ok(toneScore(sine(660),48000)>0.9);
  assert.ok(toneScore(sine(880),48000)<0.05);
  assert.equal(toneScore(new Uint8Array(2048).fill(128),48000),0);
});
test('unsupported explicit output fails closed instead of silently playing default',async()=>{
  const h=makeHarness();h.park();
  h.node('outputDevice').value='carplay';
  await h.probe.playBefore();
  assert.equal(h.probe.getMode(),'failed');
  assert.equal(h.contexts[0].oscillators.length,0);
  assert.equal(h.contexts[0].closed,true);
});
