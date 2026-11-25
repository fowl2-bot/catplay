#!/usr/bin/env python3
"""Synthetic Chromium smoke of standalone phase-0 route test (no devices).

Serves only the three local static source files over a browser-intercepted
localhost origin. Mocks Web Audio/getUserMedia before the page loads; this
proves UI behavior and resource cleanup, NEVER CarPlay/iOS route feasibility.
"""
from __future__ import annotations
from pathlib import Path
from urllib.parse import urlsplit
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
WIDTHS = [(320, 694), (390, 844), (1280, 800)]
SCRIPT = r"""
(() => {
  const probe = {streams: [], contexts: [], calls: 0, denied: false};
  class FakeAudioContext {
    constructor(){this.state='running';this.currentTime=0;this.destination={};this.closed=false;
      probe.contexts.push(this);}
    resume(){this.state='running';return Promise.resolve();}
    close(){this.closed=true;return Promise.resolve();}
    createOscillator(){return {type:'',frequency:{value:0},onended:null,
      connect(){},disconnect(){},start(){},stop(){setTimeout(()=>this.onended?.(),10);}};}
    createGain(){return {gain:{setValueAtTime(){},linearRampToValueAtTime(){}},connect(){},disconnect(){}};}
    createMediaStreamSource(){return {connect(){}};}
    createAnalyser(){return {fftSize:256,getByteTimeDomainData(a){a.fill(130);}};}
  }
  Object.defineProperty(window,'AudioContext',{configurable:true,value:FakeAudioContext});
  Object.defineProperty(navigator,'mediaDevices',{configurable:true,value:{
    getUserMedia(options){
      probe.calls++;
      if(probe.denied)return Promise.reject(new Error('denied'));
      const track={stopped:false,stop(){this.stopped=true;},addEventListener(){}};
      const stream={getTracks:()=>[track],getAudioTracks:()=>[track]};
      probe.streams.push(stream);
      return Promise.resolve(stream);
    }
  }});
  window.__syntheticProbe=probe;
})();
"""


def run(browser):
    assets = {
        '/tools/latency-route-probe.html': ('text/html', (HERE / 'latency-route-probe.html').read_bytes()),
        '/tools/latency-route-probe.css': ('text/css', (HERE / 'latency-route-probe.css').read_bytes()),
        '/tools/latency-route-probe.js': ('application/javascript', (HERE / 'latency-route-probe.js').read_bytes()),
    }
    for width, height in WIDTHS:
        context = browser.new_context(viewport={'width': width, 'height': height}, service_workers='block')
        context.add_init_script(SCRIPT)
        page = context.new_page()
        seen = []
        failures = []
        page.on('pageerror', lambda e: failures.append(str(e)))

        def serve(route):
            url = urlsplit(route.request.url)
            seen.append((route.request.method, url.hostname, url.path))
            if url.path in assets:
                typ, content = assets[url.path]
                route.fulfill(status=200, content_type=typ, body=content)
            else:
                route.fulfill(status=404, content_type='text/plain', body='not a permitted asset')

        page.route('**/*', serve)
        page.goto('http://localhost/tools/latency-route-probe.html', wait_until='load')
        assert not failures, (width, failures)
        assert 'Secure origin' in page.locator('#environment').inner_text()
        assert page.locator('#playBefore').is_disabled()
        assert page.locator('#requestMic').is_disabled()
        assert page.evaluate('window.__syntheticProbe.calls') == 0
        assert page.evaluate('window.__syntheticProbe.contexts.length') == 0
        page.locator('#parked').check()
        page.locator('#playBefore').click()
        page.wait_for_function("() => document.querySelector('#beforeChoices').disabled === false")
        assert page.locator('#requestMic').is_disabled()
        page.locator('[data-before="car"]').click()
        assert page.locator('#requestMic').is_enabled()
        page.locator('#requestMic').click()
        page.wait_for_function("() => document.querySelector('#playAfter').disabled === false")
        assert page.evaluate('window.__syntheticProbe.calls') == 1
        assert page.locator('#micStatus').inner_text().startswith('Microphone active')
        page.locator('#playAfter').click()
        page.wait_for_function("() => document.querySelector('#afterChoices').disabled === false")
        assert page.evaluate('window.__syntheticProbe.streams[0].getTracks()[0].stopped')
        assert page.evaluate('window.__syntheticProbe.contexts.every(c => c.closed)')
        page.locator('[data-after="car"]').click()
        assert 'Candidate:' in page.locator('#result').inner_text()
        assert 'No latency measured' in page.locator('#result').inner_text()
        assert page.evaluate('window.__syntheticProbe.calls') == 1
        page.locator('#stop').click()
        assert page.locator('#playBefore').is_disabled()
        assert not page.locator('#parked').is_checked()
        m = page.evaluate("""() => ({
          width:document.documentElement.clientWidth,scroll:document.documentElement.scrollWidth,
          buttons:[...document.querySelectorAll('button')].map(b=>b.getBoundingClientRect().height),
          scripts:performance.getEntriesByType('resource').map(e=>new URL(e.name).pathname)
        })""")
        assert m['scroll'] <= m['width'], (width, m)
        assert min(m['buttons']) >= 44, (width, m)
        assert set(m['scripts']) <= set(assets), (width, m)
        assert seen == [('GET','localhost','/tools/latency-route-probe.html'),
                        ('GET','localhost','/tools/latency-route-probe.css'),
                        ('GET','localhost','/tools/latency-route-probe.js')], (width, seen)
        # The same static page on a raw dongle HTTP/IP origin fails closed.
        page.goto('http://192.168.50.1/tools/latency-route-probe.html', wait_until='load')
        assert 'Unavailable:' in page.locator('#environment').inner_text()
        page.locator('#parked').check()
        assert page.locator('#playBefore').is_disabled()
        assert page.evaluate('window.__syntheticProbe.calls') == 0
        assert not failures, (width, failures)
        print(f'PASS synthetic Chromium {width}x{height}: explicit tone/mic, stop cleanup, insecure disabled, no fetch/media export')
        context.close()


if __name__ == '__main__':
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(headless=True, args=['--no-sandbox', '--disable-dev-shm-usage'])
        try:
            run(browser)
        finally:
            browser.close()
