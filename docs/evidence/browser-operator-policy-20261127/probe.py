"""Disabled historical MV3 request-attribution probe payloads.

The old 06e0cc8c fixture's Landlock restriction is by TCP port, not IP; its
seccomp filter also misses ABI/protocol/io_uring paths. AF_UNIX and inherited
or passed descriptors are not isolated. No execution override is supplied.
The payload strings document earlier synthetic loopback experiments only.
"""
# Historical test payloads only. The prior fixture is not a sufficient network
# and IPC boundary; this file deliberately cannot launch Chrome.
FIXTURE_COMMIT = '06e0cc8c972a692be01f5df331e89ca4b0aa8b14'
FIXTURE_PATH = 'tests/browser/test_browser_skip_domains_chromium.py'

ROUTES = '''            if self.path == '/hold-classification':
                hold_arrived.set()
                if not hold_release.wait(35):
                    return self.reply(503)
                return self.reply(302, location=f'http://localhost:{self.server.server_port}/probe?from=cancel')
            if self.path == '/probe-sw.js':
                body = (f"self.addEventListener('install',e=>self.skipWaiting());"
                        f"self.addEventListener('activate',e=>e.waitUntil(clients.claim()));"
                        f"self.addEventListener('message',async e=>{{try{{await fetch("
                        f"'http://localhost:{self.server.server_port}/probe?from=page-sw')}}"
                        f"catch(_){{}} e.source.postMessage('sw-finished')}});").encode()
                return self.reply(200, body, 'application/javascript')
            if self.path == '/probe-worker.js':
                body = (f"onmessage=async()=>{{try{{await fetch("
                        f"'http://localhost:{self.server.server_port}/probe?from=worker')}}"
                        f"catch(_){{}} postMessage('worker-finished')}};").encode()
                return self.reply(200, body, 'application/javascript')
            if self.path == '/probe-shared.js':
                body = (f"onconnect=e=>{{const p=e.ports[0];p.onmessage=async()=>{{"
                        f"try{{await fetch('http://localhost:{self.server.server_port}/probe?from=shared-worker')}}"
                        f"catch(_){{}}p.postMessage('shared-finished')}};p.start()}};").encode()
                return self.reply(200, body, 'application/javascript')
            if self.path.startswith('/probe?'):
                if 'from=cancel' in self.path:
                    after_cancel.set()
                return self.reply(200, b'{"ok":true}', 'application/json')
'''

PROBE = '''
@pytest.mark.visual
def test_dnr_tab_scope_and_debugger_detach_probe(isolated_extension):
    bridge, requests, proxy_requests, port, worker, page, hold_arrived, hold_release, after_cancel = isolated_extension
    base = f'http://127.0.0.1:{port}'
    target = f'http://localhost:{port}/probe'
    page.goto(base + '/canary')
    tab_id = worker.evaluate("async url => (await chrome.tabs.query({})).find(t => t.url === url).id", page.url)
    worker.evaluate("""async ({tabId,target}) => {
      globalThis._policyProbeEvents=[];
      chrome.webRequest.onBeforeRequest.addListener(
        d => {if (d.url.startsWith(target)) _policyProbeEvents.push(
          {url:d.url,tabId:d.tabId,type:d.type});}, {urls:['<all_urls>']});
      await chrome.declarativeNetRequest.updateSessionRules({addRules:[{
        id:19991, priority:1, action:{type:'block'},
        condition:{urlFilter:'|'+target,tabIds:[tabId],resourceTypes:[
          'main_frame','sub_frame','script','xmlhttprequest','other']}}]});
    }""", {'tabId':tab_id,'target':target})
    start = len(requests)
    # Page-owned fetch/XHR and iframe must settle, even if DNR blocks them.
    page_results = page.evaluate("""async target => {
      const fetchResult = await fetch(target+'?from=page-fetch').then(()=>true,()=>false);
      const xhrResult = await new Promise(resolve=>{const x=new XMLHttpRequest();
        x.onload=()=>resolve(true);x.onerror=()=>resolve(false);
        x.open('GET',target+'?from=xhr');x.send();});
      const iframeResult=await new Promise(resolve=>{const f=document.createElement('iframe');
        f.onload=()=>resolve('load');f.onerror=()=>resolve('error');
        f.src=target+'?from=iframe';document.body.appendChild(f);});
      const scriptResult=await new Promise(resolve=>{const s=document.createElement('script');
        s.onload=()=>resolve('load');s.onerror=()=>resolve('error');
        s.src=target+'?from=script';document.head.appendChild(s);});
      return {fetchResult,xhrResult,iframeResult,scriptResult};
    }""", target)
    # An MV3 extension worker has no page tabId.
    ext_result = worker.evaluate("""async target => {
      try {const r=await fetch(target+'?from=extension-sw');return r.status;}
      catch(e) {return String(e)}
    }""", target)
    # A same-origin page service worker can outlive its creator and issues -1.
    sw_result = page.evaluate("""async () => {
      const reg=await navigator.serviceWorker.register('/probe-sw.js');
      await navigator.serviceWorker.ready;
      return await new Promise(resolve=>{navigator.serviceWorker.addEventListener(
        'message',e=>resolve(e.data),{once:true});reg.active.postMessage('go');});
    }""")
    dw_result = page.evaluate("""async () => await new Promise(resolve=>{
      const w=new Worker('/probe-worker.js');w.onmessage=e=>{w.terminate();resolve(e.data)};
      w.postMessage('go');})""")
    shared_result = page.evaluate("""async () => await new Promise(resolve=>{
      const w=new SharedWorker('/probe-shared.js');w.port.onmessage=e=>{
        w.port.close();resolve(e.data)};w.port.start();w.port.postMessage('go');})""")
    other = page.context.new_page()
    try:
      other.goto(base + '/canary')
      other_result = other.evaluate("""async target => {
        try {return (await fetch(target+'?from=other-tab')).status;}
        catch(e) {return String(e)}
      }""", target)
    finally:
      other.close()
    web_events = worker.evaluate('_policyProbeEvents')
    target_requests = [r for r in requests[start:] if r[2].startswith('/probe?')]
    print('DNR_TAB_ID=',tab_id,'PAGE_RESULTS=',page_results,
          'EXT_SW=',ext_result,'PAGE_SW=',sw_result,'DEDICATED_WORKER=',dw_result,
          'SHARED_WORKER=',shared_result,'OTHER_TAB=',other_result,
          'REQUESTS=',target_requests,'WEBREQUEST=',web_events,flush=True)
    assert not [r for r in target_requests if 'from=page-fetch' in r[2]]
    assert not [r for r in target_requests if 'from=xhr' in r[2]]
    assert not [r for r in target_requests if 'from=iframe' in r[2]]
    assert not [r for r in target_requests if 'from=script' in r[2]]
    assert len([r for r in target_requests if 'from=extension-sw' in r[2]]) == 1
    assert len([r for r in target_requests if 'from=page-sw' in r[2]]) == 1
    assert len([r for r in target_requests if 'from=shared-worker' in r[2]]) == 1
    assert not [r for r in target_requests if 'from=worker' in r[2]]
    assert len([r for r in target_requests if 'from=other-tab' in r[2]]) == 1
    assert all(r[-1] for r in target_requests)

    # Probe CDP request-stage behavior on debugger detach. This uses the
    # extension's existing debugger permission, not the production policy.
    worker.evaluate('chrome.declarativeNetRequest.updateSessionRules({removeRuleIds:[19991]})')
    blocking = worker.evaluate("""() => {
      globalThis._blockingProbe = () => ({cancel:true});
      try {chrome.webRequest.onBeforeRequest.addListener(_blockingProbe,
        {urls:['<all_urls>']},['blocking']);
        return {registered:chrome.webRequest.onBeforeRequest.hasListener(_blockingProbe)};
      } catch(e) {return {error:String(e)}}
    }""")
    permission_result = page.evaluate("""async target => {
      try {return (await fetch(target+'?from=blocking-permission')).status;}
      catch(e) {return String(e)}
    }""",target)
    worker.evaluate("""() => { if (chrome.webRequest.onBeforeRequest.hasListener(_blockingProbe))
      chrome.webRequest.onBeforeRequest.removeListener(_blockingProbe); }""")
    permission_requests=[r for r in requests if 'from=blocking-permission' in r[2]]
    print('WEBREQUEST_BLOCKING=',blocking,'RESULT=',permission_result,
          'WIRE=',permission_requests,flush=True)
    assert permission_result == 200 and len(permission_requests) == 1
    paused = worker.evaluate("""async ({tabId,url}) => {
      const target={tabId}; await chrome.debugger.attach(target,'1.3');
      await chrome.debugger.sendCommand(target,'Fetch.enable',{patterns:[
        {urlPattern:'*',requestStage:'Request'}]});
      const got=new Promise(resolve=>{const listener=(source,method,params)=>{
        if(source.tabId===tabId && method==='Fetch.requestPaused'){
          chrome.debugger.onEvent.removeListener(listener); resolve(params.request.url);
        }};chrome.debugger.onEvent.addListener(listener);});
      await chrome.tabs.update(tabId,{url}); const request=await got;
      await chrome.debugger.detach(target);return request;
    }""", {'tabId':tab_id,'url':target+'?from=detach'})
    page.wait_for_url('**/probe?from=detach')
    page.wait_for_load_state('load')
    after_detach=[r for r in requests if 'from=detach' in r[2]]
    print('CDP_PAUSED=',paused,'AFTER_DETACH=',after_detach,flush=True)
    assert len(after_detach) == 1


@pytest.mark.visual
def test_command_cancel_after_claim_probe(isolated_extension, monkeypatch):
    import lib
    from lib.browser.queue import send_browser_command
    bridge, requests, proxy_requests, port, worker, page, hold_arrived, hold_release, after_cancel = isolated_extension
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    cancel = threading.Event()
    finished = threading.Event()
    result = []
    def execute():
        result.append(send_browser_command('fetch_url', {
            'url':f'http://127.0.0.1:{port}/hold-classification'}, timeout=35,
            client_id=bridge.client_id, owner_user_id='1', cancel_event=cancel))
        finished.set()
    thread = threading.Thread(target=execute)
    thread.start()
    try:
        assert hold_arrived.wait(35), 'extension did not start the controlled preflight'
        cancel.set()
        assert finished.wait(35), 'queue did not report cancellation'
        assert result[0][0] is None and 'cancel' in result[0][1].lower()
        before = len(requests)
        hold_release.set()
        assert after_cancel.wait(35), 'no controlled redirect observed after cancellation'
        observed = [r for r in requests[before:] if 'from=cancel' in r[2]]
        print('CANCEL_RESULT=',result,'AFTER_CANCEL=',observed,flush=True)
        assert len(observed) == 1 and observed[0][-1]
    finally:
        hold_release.set()
        thread.join(35)


@pytest.mark.visual
def test_policy_add_after_claim_probe(isolated_extension, monkeypatch):
    import lib
    from lib.browser.queue import send_browser_command
    from lib.search.url_blocklist import blocked_url
    bridge, requests, proxy_requests, port, worker, page, hold_arrived, hold_release, after_cancel = isolated_extension
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    completed = threading.Event()
    result = []
    url = f'http://127.0.0.1:{port}/hold-classification'
    destination = f'http://localhost:{port}/probe?from=cancel'
    def execute():
        result.append(send_browser_command('fetch_url', {'url':url}, timeout=35,
            client_id=bridge.client_id, owner_user_id='1'))
        completed.set()
    thread = threading.Thread(target=execute)
    thread.start()
    try:
        assert hold_arrived.wait(35), 'extension did not start the controlled preflight'
        # This unrelated synthetic ban does not match either loopback endpoint.
        monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'never-contact.invalid'})
        assert blocked_url(url, lib.SKIP_DOMAINS) is None
        assert blocked_url(destination, lib.SKIP_DOMAINS) is None
        new_result, new_error = send_browser_command('fetch_url', {'url':url}, timeout=35,
            client_id=bridge.client_id, owner_user_id='1')
        assert new_result is None and 'browser_policy_unenforceable' in new_error
        before = len(requests)
        hold_release.set()
        assert after_cancel.wait(35), 'the already delivered preflight did not continue'
        assert completed.wait(35), 'the already delivered command did not settle'
        observed = [r for r in requests[before:] if 'from=cancel' in r[2]]
        print('POLICY_ADD fresh_refusal=',new_error,'old_result=',result,
              'allowed_loopback_requests=',observed,flush=True)
        assert observed and all(r[-1] for r in observed)
    finally:
        hold_release.set()
        thread.join(35)
'''


def main():
    raise SystemExit(
        'Historical probe disabled: a verified external destination-IP and '
        'Unix/descriptor isolation boundary is required before launching Chrome.'
    )


if __name__ == '__main__':
    main()
