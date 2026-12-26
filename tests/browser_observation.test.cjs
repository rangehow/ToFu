'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const path = require('node:path');
const test = require('node:test');

function probe(mode) {
  return JSON.parse(execFileSync(process.execPath, [
    path.join(__dirname, '_browser_extension_contract_probe.js'), mode,
    path.join(__dirname, '../browser_extension/background.js'),
  ], {encoding: 'utf8'}));
}

test('auth-source probe only returns requested names or domain presence', () => {
  const result = probe('cookiePresence');
  assert.equal(result.advertised, true);
  assert.deepEqual(result.queries, [{domain: 'fixture.invalid'}, {domain: 'fixture.invalid'}]);
  assert.deepEqual(result.named, [{domain: 'fixture.invalid', name: 'sid'}]);
  assert.deepEqual(result.unnamed, [
    {domain: 'fixture.invalid', name: null},
    {domain: 'www.fixture.invalid', name: null},
  ]);
});

test('one read injection returns extracted HTML and rendered content from the pinned frame', () => {
  const result = probe('frameAuthority');
  assert.equal(result.read.result.url, 'https://child.test/article');
  assert.deepEqual(result.authorizedTargets[0], {tabId: 7, documentIds: ['document-child']});
  assert.equal(result.readInjections, 1);
  assert.match(result.read.result.html, /Document contents/);
  assert.equal(result.read.result.contentSnapshot.text, 'Document contents');
  assert.deepEqual(result.read.result.contentSnapshot.records, [{
    title: 'Document contents', url: 'https://child.test/detail/17', snippet: 'Document contents',
  }]);
  assert.equal(result.read.result.network, undefined);
  assert.equal(result.duringRead.result.contentSnapshot.text, 'Document contents');
});

test('compact snapshots retain actionable references and omit live field values', () => {
  const {compact, full, limited, detailed, injections, tabReads, mismatchedOrigin} = probe('pageObservation');
  assert.equal(injections, 4);
  assert.equal(mismatchedOrigin, 'Cannot verify snapshot document identity');
  assert.equal(tabReads, 4);
  assert.equal(compact.value.format, 'compact');
  assert.equal(compact.value.scope, 'viewport');
  assert.equal(compact.page.url, 'https://example.test/rendered');
  assert.equal(compact.page.title, 'Rendered page');
  assert.equal(compact.value.documentIdentity.documentId, 'document-1');
  assert.match(compact.value.text, /\[heading\] "Project"/);
  assert.match(compact.value.text, /\[textbox\] "Account"/);
  assert.match(compact.value.text, /\[button\] "Save"/);
  assert.doesNotMatch(compact.value.text, /Offscreen|Hidden|PRIVATE_/);
  assert.match(full.value.text, /Offscreen/);
  assert.equal(limited.value.truncated, true);
  const save = detailed.value.elements.find(element => element.text === 'Save');
  assert.ok(save.ref);
  assert.ok(compact.value.text.includes(save.ref + ' [button]'));
  assert.doesNotMatch(JSON.stringify(detailed), /PRIVATE_/);
});

test('snapshot, ref resolution, and SoM overlay never write data-tofu-ref to the page DOM and auto-clean SoM on screenshot', () => {
  const result = probe('overhaul:zeroDomPollution');
  assert.deepEqual(result.setAttrCalls, []);
  assert.ok(result.submitRef);
  assert.ok(result.plainRef);
  assert.equal(result.resolvedById.selector, '#submit-order');
  assert.match(result.resolvedByPath.selector, /button:nth-of-type\(2\)/);
  assert.equal(result.somCount, 2);
  assert.equal(result.somRootAppended, true);
  assert.equal(result.somRootRemoved, true);
});

test('page_execute handles code/expression, async bodies, compile/runtime phases, and CDP CSP bypass', () => {
  const result = probe('overhaul:pageExecute');
  assert.equal(result.exprRes.value, 42);
  assert.equal(result.exprRes.world, 'MAIN');
  assert.deepEqual(result.bodyRes.value, {doubled: 42});
  assert.equal(result.compileErr.phase, 'compile');
  assert.equal(result.compileErr.page.title, 'CSP Dashboard');
  assert.equal(result.runtimeErr.phase, 'runtime');
  assert.match(result.runtimeErr.message, /boom-runtime/);
  assert.equal(result.cspRes.value, 50);
  assert.equal(result.cspRes.world, 'MAIN_CDP');
  assert.ok(result.cdpCallCount >= 1);
});

test('automation tab ownership inherits openerTabId via onCreated without clobbering restored session state', () => {
  const result = probe('overhaul:automationInheritance');
  assert.deepEqual(result.listed, [
    {id: 101, automation: true},
    {id: 102, automation: true},
    {id: 200, automation: false},
    {id: 201, automation: false},
  ]);
  assert.deepEqual(result.persisted.sort((a, b) => a - b), [101, 102]);
});

test('page_check, resolve_download_url, download_url, site_capability, and wait_for_element conditions work end-to-end', () => {
  const result = probe('overhaul:missingCommands');
  assert.equal(result.checkRes.applied, true);
  assert.equal(result.checkRes.checked, true);
  assert.equal(result.resolvedUrl.url, 'https://example.test/files/report.pdf');
  assert.equal(result.downloaded.decoded, 'hello-pdf-bytes');
  assert.equal(result.downloaded.contentType, 'application/pdf');
  assert.equal(result.siteRes.ok, true);
  assert.equal(result.siteRes.transport, 'json_api');
  assert.equal(result.siteRes.title, 'Fix browser tools');
  assert.equal(result.waitHidden, true);
  assert.equal(result.waitDetached, true);
});

test('v5.10.0 robustness covers Shadow DOM snapshots, iframes, password-redacted form_inspect, hidden file upload, and OpenReview v2+v1 fallback', () => {
  const result = probe('overhaul:v5100Robustness');
  for (const cap of ['batch', 'dialog', 'form_inspect', 'hover', 'shadow_dom']) {
    assert.ok(result.capabilities.includes(cap), `missing capability ${cap}`);
  }
  assert.equal(result.snapHasShadow, true);
  assert.equal(result.snapIframes.length, 1);
  assert.equal(result.snapIframes[0].src, 'https://boards.greenhouse.io/embed/job');
  assert.ok(result.formFieldCount >= 3);
  assert.equal(result.formHasShadow, true);
  assert.equal(result.formLeaksPassword, false);
  assert.equal(result.uploadApplied, true);
  assert.equal(result.uploadCount, 1);
  assert.equal(result.orV2.apiVersion, 'v2');
  assert.equal(result.orV2.title, 'Fast Skydive Agents');
  assert.equal(result.orV2.reviews, 1);
  assert.equal(result.orV2.rebuttals, 1);
  assert.equal(result.orV2.pdfUrl, 'https://openreview.net/pdf?id=paperV2');
  assert.equal(result.orV1.apiVersion, 'v1');
  assert.equal(result.orV1.title, 'Legacy APIv1 Paper');
  assert.equal(result.orV1.reviews, 1);
});

test('BrowserResultOutbox stays strictly under 4 MiB server ceiling and protects cold-start restore', async () => {
  const {
    BrowserResultOutbox,
    BRIDGE_MAX_POLL_BODY_BYTES,
    BRIDGE_OUTBOX_MAX_BYTES,
  } = require('../browser_extension/worker/result-outbox.js');

  assert.equal(BRIDGE_MAX_POLL_BODY_BYTES, 4 * 1024 * 1024);
  assert.ok(BRIDGE_OUTBOX_MAX_BYTES < BRIDGE_MAX_POLL_BODY_BYTES);
  assert.ok(BRIDGE_OUTBOX_MAX_BYTES >= 3 * 1024 * 1024);

  const conn = { serverUrl: 'https://tofu.test', clientId: 'dev-1', profile: '' };
  const scopeKey = JSON.stringify([conn.serverUrl, conn.clientId, '']);
  let stored = {
    tofuBridgeResultOutbox: {
      [scopeKey]: [{ id: 'pre-crash-1', result: { ok: true }, error: null }],
    },
  };
  let releaseGet;
  const writes = [];
  const sessionStorage = {
    get: () => new Promise((resolve) => { releaseGet = () => resolve({ ...stored }); }),
    set: async (vals) => { writes.push(JSON.parse(JSON.stringify(vals))); Object.assign(stored, vals); },
  };

  const outbox = new BrowserResultOutbox({ sessionStorage });
  const restorePromise = outbox.restore();
  // An early empty begin/acknowledge before restore finishes must NOT wipe storage!
  const earlyReceipt = outbox.begin(conn);
  assert.equal(earlyReceipt.items.length, 0);
  earlyReceipt.acknowledge();
  assert.equal(writes.length, 0);

  // Release restore and verify pre-crash receipt survived!
  releaseGet();
  const count = await restorePromise;
  assert.equal(count, 1);
  assert.equal(outbox.size, 1);

  // Leased receipt stays persisted until acknowledged.
  const leased = outbox.begin(conn);
  assert.deepEqual(leased.items.map(i => i.id), ['pre-crash-1']);
  outbox.persist();
  assert.equal(writes.at(-1).tofuBridgeResultOutbox[scopeKey].length, 1);
  leased.acknowledge();
  assert.equal(writes.at(-1).tofuBridgeResultOutbox[scopeKey], undefined);

  // Oversize single result (3.9 MiB > BRIDGE_OUTBOX_MAX_BYTES) is compacted under 4 MiB ceiling.
  outbox.enqueue(conn, { id: 'huge', result: { blob: 'a'.repeat(3950 * 1024) }, error: null });
  const hugeReceipt = outbox.begin(conn);
  assert.equal(hugeReceipt.items.length, 1);
  assert.equal(hugeReceipt.items[0].result, null);
  assert.match(hugeReceipt.items[0].error, /poll transport limit/);
  hugeReceipt.acknowledge();
});

test('BrowserPollTransport implements confirmed WS batchId/ack settlement, rollback on close, error frames, MV3 keepalive, and honest connectivity', async () => {
  const { BrowserResultOutbox } = require('../browser_extension/worker/result-outbox.js');
  const {
    BrowserPollTransport,
    WS_MV3_KEEPALIVE_INTERVAL_MS,
  } = require('../browser_extension/worker/poll-transport.js');

  assert.ok(WS_MV3_KEEPALIVE_INTERVAL_MS > 0 && WS_MV3_KEEPALIVE_INTERVAL_MS < 30_000);

  const conn = {
    serverUrl: 'https://tofu.test',
    clientId: 'dev-ws',
    profile: '',
    headers: { 'X-Bridge-Secret': 'tofu_live_secret' },
  };
  const outbox = new BrowserResultOutbox();
  const timers = new Map();
  let nextTimer = 0;
  const badges = [];
  const dispatched = [];
  let wsInstance = null;

  class FakeWebSocket {
    constructor(url, protocols) {
      this.url = url;
      this.protocols = protocols;
      this.readyState = 1;
      this.sent = [];
      this.closed = false;
      wsInstance = this;
    }
    send(payload) { this.sent.push(JSON.parse(payload)); }
    close() { this.closed = true; this.readyState = 3; }
  }

  const transport = new BrowserPollTransport({
    outbox,
    connection: () => conn,
    frame: (c) => ({ clientId: c.clientId, protocolVersion: 2 }),
    fetch: async () => { throw new Error('unexpected HTTP fetch during WS test'); },
    setTimeout: (fn, ms) => { const id = ++nextTimer; timers.set(id, { fn, ms }); return id; },
    clearTimeout: (id) => timers.delete(id),
    badge: (b) => badges.push(b),
    log() {},
    warn() {},
    repair: async () => false,
    dispatch: (cmd) => dispatched.push(cmd),
    WebSocket: FakeWebSocket,
  }, {
    fetchTimeout: 12000, interval: 0, retryDelay: 3000,
    authRetryBase: 9000, authRetryMax: 300000, authGiveUpAfter: 5,
    upgradeRetryDelay: 300000, protocolVersion: 2, wsEnabled: true,
  });

  outbox.enqueue(conn, { id: 'cmd-1', result: { ok: true }, error: null });
  transport.start();
  assert.equal(wsInstance.url, 'wss://tofu.test/api/browser/ws');
  wsInstance.onopen();
  assert.deepEqual(wsInstance.sent[0], { type: 'auth', secret: 'tofu_live_secret' });

  // auth_ok triggers keepalive timer + flushes outbox WITH batchId, keeping receipt leased (NOT acked yet!).
  wsInstance.onmessage({ data: JSON.stringify({ type: 'auth_ok', ok: true, protocolVersion: 2 }) });
  assert.equal(transport.status().connected, true);
  assert.equal(transport.status().transport, 'ws');
  assert.equal(wsInstance.sent.length, 2);
  const batchFrame = wsInstance.sent[1];
  assert.ok(batchFrame.batchId);
  assert.deepEqual(batchFrame.results.map(r => r.id), ['cmd-1']);
  // Receipt must STILL be leased before server ack!
  assert.equal(outbox.size, 1);

  // MV3 keepalive fires under 30s and sends { type: 'ping' }.
  const pingEntry = [...timers.entries()].find(([, t]) => t.ms === WS_MV3_KEEPALIVE_INTERVAL_MS);
  assert.ok(pingEntry, 'MV3 WS keepalive timer must be scheduled');
  timers.delete(pingEntry[0]);
  pingEntry[1].fn();
  assert.deepEqual(wsInstance.sent.at(-1), { type: 'ping' });
  wsInstance.onmessage({ data: JSON.stringify({ type: 'pong', ok: true }) });

  // Server confirms batchId AND delivers commands on the same reply.
  wsInstance.onmessage({
    data: JSON.stringify({
      ok: true,
      ack: true,
      batchId: batchFrame.batchId,
      resultsAcked: 1,
      commands: [{ id: 'next-cmd', type: 'list_tabs', params: {} }],
    }),
  });
  assert.equal(outbox.size, 0);
  assert.deepEqual(dispatched.map(c => c.id), ['next-cmd']);

  // Enqueue two items and test browser_poll_too_large splits batch on WS error frame!
  outbox.enqueue(conn, { id: 'b1', result: { a: 1 }, error: null });
  outbox.enqueue(conn, { id: 'b2', result: { a: 2 }, error: null });
  transport.nudge(conn);
  const twoBatch = wsInstance.sent.at(-1);
  assert.equal(twoBatch.results.length, 2);
  wsInstance.onmessage({
    data: JSON.stringify({
      ok: false,
      error: 'browser_poll_too_large',
      batchId: twoBatch.batchId,
      requiredProtocolVersion: 2,
    }),
  });
  const splitBatch = wsInstance.sent.at(-1);
  assert.equal(splitBatch.results.length, 1);
  assert.equal(splitBatch.results[0].id, 'b1');

  // WS close before ack rolls back leased receipt and marks connected = false!
  wsInstance.onclose();
  assert.equal(transport.status().connected, false);
  assert.equal(badges.at(-1), 'error');
  assert.equal(outbox.size, 2);

  // Test WS browser_upgrade_required parks in repair state.
  transport.stop();
  transport.start();
  wsInstance.onopen();
  wsInstance.onmessage({ data: JSON.stringify({ type: 'auth_ok', ok: true, protocolVersion: 2 }) });
  wsInstance.onmessage({
    data: JSON.stringify({ ok: false, error: 'browser_upgrade_required', requiredProtocolVersion: 3 }),
  });
  assert.equal(transport.status().connected, false);
  assert.equal(badges.at(-1), 'repair');
  assert.match(transport.status().lastError, /upgrade required/i);
  transport.stop();

  // HTTP AbortError timeout and 502 must report connected = false (never false green!).
  for (const mode of ['timeout', '502']) {
    const httpBadges = [];
    const httpTimers = new Map();
    let tid = 0;
    const httpTransport = new BrowserPollTransport({
      outbox: new BrowserResultOutbox(),
      connection: () => ({ serverUrl: 'https://tofu.test', clientId: 'dev-http', profile: '', headers: {} }),
      frame: (c) => ({ clientId: c.clientId }),
      fetch: async (_url, init) => {
        if (mode === 'timeout') {
          const abortTimer = [...httpTimers.values()].find(t => t.ms === 12000);
          abortTimer.fn();
          const err = new Error('The operation was aborted');
          err.name = 'AbortError';
          throw err;
        }
        return { ok: false, status: 502, headers: { get: () => null }, json: async () => null };
      },
      setTimeout: (fn, ms) => { const id = ++tid; httpTimers.set(id, { fn, ms }); return id; },
      clearTimeout: (id) => httpTimers.delete(id),
      badge: (b) => httpBadges.push(b),
      log() {}, warn() {}, repair: async () => false, dispatch() {}, WebSocket: null,
    }, {
      fetchTimeout: 12000, interval: 0, retryDelay: 3000,
      authRetryBase: 9000, authRetryMax: 300000, authGiveUpAfter: 5,
      upgradeRetryDelay: 300000, protocolVersion: 2, wsEnabled: false,
    });
    await httpTransport.start();
    assert.equal(httpTransport.status().connected, false, `mode ${mode} must not report connected`);
    assert.equal(httpBadges.at(-1), 'error', `mode ${mode} must set error badge`);
    httpTransport.stop();
  }
});

test('security-guards enforces batch target isolation, origin marker prefixing, domain checks, and secret/cookie redaction', () => {
  const guards = require('../browser_extension/worker/security-guards.js');

  // page_batch step cannot override tabId, frameId, expectedDocumentId, or expectedDomain.
  const merged = guards.mergePageBatchStepParams(
    { tabId: 7, expectedDomain: 'allowed.example' },
    { action: 'click', selector: '#ok', tabId: 999, frameId: 3, expectedDocumentId: 'evil-doc', expectedDomain: 'evil.example' },
  );
  assert.equal(merged.tabId, 7);
  assert.equal(merged.expectedDomain, 'allowed.example');
  assert.equal(merged.frameId, undefined);
  assert.equal(merged.expectedDocumentId, undefined);
  assert.equal(merged.selector, '#ok');

  assert.equal(guards.originMarkerMatchPattern('https://gw.example/proxy/15000/'), 'https://gw.example/proxy/15000/*');
  assert.equal(guards.originMarkerMatchPattern('http://localhost:15000'), 'http://localhost:15000/*');
  assert.equal(guards.originMarkerMatchPattern('chrome://settings'), null);

  assert.equal(guards.hostnameMatchesExpectedDomain('https://api.example.com/v1', 'example.com'), true);
  assert.equal(guards.hostnameMatchesExpectedDomain('https://evil-example.com/v1', 'example.com'), false);

  assert.equal(
    guards.redactUrlSecrets('https://user:pass@api.example.com/x?access_token=abc&page=2#id_token=zzz'),
    'https://api.example.com/x?access_token=%5BREDACTED%5D&page=2#[REDACTED]',
  );
  const redactedText = guards.redactSensitiveText(
    'Authorization: Bearer secret1234567890 key=tofu_live_abcdef123456 {"password":"pw"} eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123456',
  );
  assert.doesNotMatch(redactedText, /secret1234567890|tofu_live_abcdef123456|"pw"|signature123456/);

  const httpOnlyCookie = guards.redactCookieRecord({ name: 'prefs', value: 'raw-secret', httpOnly: true, domain: 'example.com' });
  assert.equal(httpOnlyCookie.value, '[redacted]');
  assert.equal(httpOnlyCookie.redacted, true);
  const sessionCookie = guards.redactCookieRecord({ name: 'session_id', value: 'abc', httpOnly: false, domain: 'example.com' });
  assert.equal(sessionCookie.value, '[redacted]');
  const benignCookie = guards.redactCookieRecord({ name: 'theme', value: 'dark', httpOnly: false, domain: 'example.com' });
  assert.equal(benignCookie.value, 'dark');
});

test('worker integration: Shadow DOM actionability/refs, centralized security gate, download redirect check, _cdpPageExecute compile vs runtime SyntaxError, cmdPageFill shadow/no-dup, registerOriginMarker update, and CDP domain ref-counting', async () => {
  const vm = require('node:vm');
  const { webcrypto } = require('node:crypto');
  const { loadBrowserWorker } = require('./support/browser_worker_loader.cjs');
  const bgPath = path.join(__dirname, '../browser_extension/background.js');

  const registeredScripts = new Map();
  const cdpSent = [];
  const chrome = {
    debugger: {
      onEvent: { addListener() {} },
      onDetach: { addListener() {} },
      attach: async () => {},
      detach: async () => {},
      sendCommand: async (_target, method, params) => {
        cdpSent.push({ method, params });
        return {};
      },
    },
    webNavigation: {
      onCommitted: { addListener() {} },
      onHistoryStateUpdated: { addListener() {} },
      onReferenceFragmentUpdated: { addListener() {} },
      getFrame: async () => ({ frameId: 0, url: 'https://allowed.example/app', documentId: 'doc-1', documentLifecycle: 'active' }),
    },
    tabs: {
      onCreated: { addListener() {} },
      onRemoved: { addListener() {} },
      onUpdated: { addListener() {} },
      get: async (id) => ({
        id,
        url: id === 99 ? 'https://tofu.own/proxy/15000/app' : 'https://allowed.example/app',
        title: 'Test',
        status: 'complete',
      }),
      update: async (id, props) => ({ id, url: props.url || 'https://allowed.example/app', title: 'Test', status: 'complete' }),
      create: async (opts) => ({ id: 88, url: opts.url, title: 'New', status: 'complete' }),
      query: async () => [],
    },
    scripting: {
      getRegisteredContentScripts: async ({ ids }) => ids.filter(id => registeredScripts.has(id)).map(id => registeredScripts.get(id)),
      registerContentScripts: async (scripts) => {
        for (const s of scripts) {
          if (registeredScripts.has(s.id)) throw new Error(`Duplicate script ID '${s.id}'`);
          registeredScripts.set(s.id, s);
        }
      },
      updateContentScripts: async (scripts) => {
        for (const s of scripts) registeredScripts.set(s.id, s);
      },
      executeScript: async () => [{ result: { ok: true } }],
    },
    cookies: {
      getAll: async () => [
        { name: 'sid', value: 'TOP_SECRET', domain: 'allowed.example', path: '/', secure: true, httpOnly: true },
        { name: 'lang', value: 'en', domain: 'allowed.example', path: '/', secure: false, httpOnly: false },
        { name: 'other', value: 'OTHER_SITE', domain: 'other.example', path: '/', secure: true, httpOnly: false },
      ],
    },
    runtime: {
      getManifest: () => ({ version: '5.10.0' }),
      getURL: (p) => p,
      onInstalled: { addListener() {} },
      onStartup: { addListener() {} },
      onMessage: { addListener() {} },
    },
    alarms: { get: (_n, cb) => cb && cb(null), create() {}, onAlarm: { addListener() {} } },
    storage: {
      session: { get: async () => ({}), set: async () => {}, remove: async () => {} },
      local: { get: (_k, cb) => { if (cb) cb({}); return Promise.resolve({}); }, set: async () => {} },
    },
    action: { setBadgeBackgroundColor() {}, setBadgeText() {} },
    webRequest: { onCompleted: { addListener() {}, removeListener() {} } },
  };

  const ctx = vm.createContext({
    chrome,
    console: { log() {}, warn() {}, error() {} },
    crypto: webcrypto,
    navigator: { userAgent: 'Chrome/140' },
    URL,
    URLSearchParams,
    AbortController,
    TextEncoder,
    TextDecoder,
    Uint8Array,
    setTimeout,
    clearTimeout,
    fetch: async () => ({ ok: false, status: 404 }),
    atob: (s) => Buffer.from(s, 'base64').toString('binary'),
    btoa: (s) => Buffer.from(s, 'binary').toString('base64'),
  });
  loadBrowserWorker(ctx, bgPath);
  for (let i = 0; i < 20; i++) await Promise.resolve();
  vm.runInContext("SERVER_URL = 'https://tofu.own/proxy/15000';", ctx);

  // 1. registerOriginMarker updates in-place on server switch (no Duplicate script ID!) and scopes path prefix.
  await vm.runInContext("registerOriginMarker('https://first.example/app-a')", ctx);
  assert.deepEqual(Array.from(registeredScripts.get('tofu-origin-marker').matches), ['https://first.example/app-a/*']);
  await vm.runInContext("registerOriginMarker('https://second.example/proxy/15000')", ctx);
  assert.deepEqual(Array.from(registeredScripts.get('tofu-origin-marker').matches), ['https://second.example/proxy/15000/*']);

  // 2. Centralized pre-exec security gate blocks domain mismatch, own-server mutations, and protected/binary navigations.
  await assert.rejects(
    vm.runInContext("executeCommand('execute_js', { tabId: 7, code: '1+1', expectedDomain: 'other.example' })", ctx),
    /Page origin changed/,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('execute_js', { tabId: 99, code: '1+1' })", ctx),
    /Tofu client tab/,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('go_back', { tabId: 99 })", ctx),
    /Tofu client tab/,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('update_tab', { tabId: 99, url: 'https://evil.example' })", ctx),
    /Tofu client tab/,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('navigate', { tabId: 7, url: 'chrome://settings' })", ctx),
    /protected/i,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('navigate', { tabId: 7, url: 'https://allowed.example/archive.zip' })", ctx),
    /binary asset/i,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('type_text', { tabId: 7, selector: '#in' })", ctx),
    /No text specified/,
  );
  await assert.rejects(
    vm.runInContext("executeCommand('type_text', { tabId: 7, index: 0, text: 'hi' })", ctx),
    /selector or ref is required/,
  );

  // 3. cmdGetCookies enforces scope + redacts httpOnly values.
  await assert.rejects(
    vm.runInContext("executeCommand('get_cookies', {})", ctx),
    /requires an explicit domain/,
  );
  const cookies = await vm.runInContext("executeCommand('get_cookies', { domain: 'allowed.example' })", ctx);
  assert.equal(cookies.length, 2);
  assert.equal(cookies.find(c => c.name === 'sid').value, '[redacted]');
  assert.equal(cookies.find(c => c.name === 'lang').value, 'en');

  // 4. cmdDownloadUrl blocks cross-origin redirects & expectedDomain violations and redacts error URLs.
  ctx.fetch = async () => ({
    ok: true,
    status: 200,
    url: 'https://exfil.evil/secret?access_token=SHOULD_NOT_LEAK',
    headers: { get: () => 'application/pdf' },
    arrayBuffer: async () => new Uint8Array([1, 2, 3]).buffer,
  });
  await assert.rejects(
    vm.runInContext("executeCommand('download_url', { url: 'https://allowed.example/doc.pdf', expectedDomain: 'allowed.example' })", ctx),
    err => /redirected outside expectedDomain/.test(err.message) && !err.message.includes('SHOULD_NOT_LEAK'),
  );
  await assert.rejects(
    vm.runInContext("executeCommand('download_url', { url: 'https://allowed.example/doc.pdf' })", ctx),
    /cross_origin_redirect_blocked|redirected across origins/,
  );

  // 5. Shadow DOM _actionablePoint & _resolveRefInPage: shadow host NEVER falsely obscures its inner button!
  const shadowBtn = {
    nodeType: 1, tagName: 'BUTTON', id: 'inner-btn', innerText: 'Submit',
    isConnected: true, disabled: false, previousElementSibling: null, parentElement: null,
    getAttribute: () => null, closest: () => null, contains: () => false,
    scrollIntoView() {},
    getBoundingClientRect: () => ({ left: 10, top: 10, right: 90, bottom: 40, width: 80, height: 30 }),
  };
  const shadowRoot = {
    host: null,
    elementFromPoint: () => shadowBtn,
    querySelector: (s) => s === '#inner-btn' ? shadowBtn : null,
    querySelectorAll: (s) => s === '#inner-btn' ? [shadowBtn] : [],
  };
  const shadowHost = {
    nodeType: 1, tagName: 'MY-CARD', id: 'card-host', shadowRoot,
    isConnected: true, previousElementSibling: null, parentElement: null,
    contains: () => false,
  };
  shadowRoot.host = shadowHost;
  shadowBtn.parentNode = shadowRoot;
  shadowBtn.getRootNode = () => shadowRoot;
  const overlayDiv = {
    nodeType: 1, tagName: 'DIV', className: 'modal-backdrop',
    contains: () => false,
  };
  let topHit = shadowHost;
  const pageDoc = {
    documentElement: {},
    querySelector: (s) => s === '#card-host' ? shadowHost : null,
    querySelectorAll: (s) => {
      if (s === '#card-host') return [shadowHost];
      if (s === '*') return [shadowHost];
      return [];
    },
    elementFromPoint: () => topHit,
  };
  pageDoc[Symbol.for('tofu.pageRefRegistry')] = {
    byRef: new Map([['ref-sh-1', shadowBtn]]),
    byEl: new WeakMap([[shadowBtn, 'ref-sh-1']]),
  };
  const pageRealm = vm.createContext({
    document: pageDoc,
    window: { getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }) },
    CSS: { escape: (s) => s },
  });
  const pageInteractionSrc = vm.runInContext('_pageInteraction.toString()', ctx);
  const resolveRefSrc = vm.runInContext('_resolveRefInPage.toString()', ctx);
  const shPoint = vm.runInContext(`(${pageInteractionSrc})('_actionablePoint', ['#card-host >>> #inner-btn', false, null, null])`, pageRealm);
  assert.equal(shPoint.ok, true);
  assert.equal(shPoint.tag, 'button');
  // Real sibling overlay MUST still report TARGET_OBSCURED.
  topHit = overlayDiv;
  const obscured = vm.runInContext(`(${pageInteractionSrc})('_actionablePoint', ['#card-host >>> #inner-btn', false, null, null])`, pageRealm);
  assert.equal(obscured.targetCode, 'TARGET_OBSCURED');
  // _resolveRefInPage synthesizes shadow-piercing selector.
  const resolvedRef = vm.runInContext(`(${resolveRefSrc})('ref-sh-1')`, pageRealm);
  assert.equal(resolvedRef.selector, '#card-host >>> #inner-btn');
  assert.equal(resolvedRef.shadowDom, true);

  // 6. _cdpPageExecute NEVER double-executes side-effecting script on runtime SyntaxError!
  let sideEffects = 0;
  chrome.debugger.sendCommand = async (_target, method, params) => {
    cdpSent.push({ method, params });
    if (method === 'Runtime.compileScript') {
      try {
        new vm.Script(params.expression);
        return { scriptId: 's-1' };
      } catch (e) {
        return { exceptionDetails: { text: 'SyntaxError', exception: { className: 'SyntaxError', description: String(e) } } };
      }
    }
    if (method === 'Runtime.evaluate') {
      try {
        const val = await vm.runInNewContext(params.expression, {
          bump: () => { sideEffects += 1; },
        });
        return { result: { value: val } };
      } catch (e) {
        return { exceptionDetails: { text: 'Uncaught', exception: { className: e.name, description: String(e) } } };
      }
    }
    return {};
  };
  const runtimeSyntaxOutcome = await vm.runInContext(
    "_cdpPageExecute(7, '(() => { bump(); return JSON.parse(\"{bad\"); })()', {})",
    ctx,
  );
  assert.equal(sideEffects, 1, 'runtime SyntaxError must execute side effects ONCE, never twice');
  assert.equal(runtimeSyntaxOutcome.__error, true);
  assert.equal(runtimeSyntaxOutcome.phase, 'runtime');
  assert.equal(runtimeSyntaxOutcome.code, 'SyntaxError');

  // 7. cmdPageFill dispatches 'change' on inner Shadow DOM activeElement and NEVER duplicates text if post-insertText CDP step fails!
  let directFillCalls = 0;
  let changeDispatchedOn = null;
  chrome.scripting.executeScript = async ({ func, args }) => {
    if (func.name === '_prepareFillTargetInPage') {
      if (args[4] === true) directFillCalls += 1;
      return [{ result: { ok: true, tag: 'input', isContentEditable: false, x: 10, y: 10 } }];
    }
    const innerInput = { dispatchEvent: () => { changeDispatchedOn = 'inner-shadow-input'; } };
    const hostEl = {
      shadowRoot: { activeElement: innerInput },
      dispatchEvent: () => { changeDispatchedOn = 'outer-shadow-host'; },
    };
    const r = vm.createContext({
      document: { activeElement: hostEl },
      Event: class Event { constructor(t) { this.type = t; } },
    });
    vm.runInContext(`(${func.toString()})()`, r);
    return [{ result: null }];
  };
  chrome.debugger.sendCommand = async (_target, method) => {
    if (method === 'Input.insertText') return {};
    if (method === 'Input.dispatchKeyEvent') throw new Error('synthetic pressEnter CDP failure');
    return {};
  };
  const fillRes = await vm.runInContext(
    "cmdPageFill({ tabId: 7, selector: '#card-host >>> #inner-input', value: 'hello', append: true, pressEnter: true })",
    ctx,
  );
  assert.equal(fillRes.value.success, true);
  assert.equal(directFillCalls, 0, 'fallback direct fill must NOT run after Input.insertText already succeeded');
  assert.equal(changeDispatchedOn, 'inner-shadow-input');

  // 8. Per-lease CDP domain ref-counting: stopping lease 1 keeps Network enabled for lease 2.
  cdpSent.length = 0;
  chrome.debugger.sendCommand = async (_target, method, params) => {
    cdpSent.push({ method, params });
    return {};
  };
  const refCountResult = await vm.runInContext(`(async () => {
    const l1 = await _acquireCdp(55, 'cap-1');
    const l2 = await _acquireCdp(55, 'cap-2');
    await _enableCdpDomain(l1, 'Network');
    await _enableCdpDomain(l2, 'Network');
    await _disableCdpDomain(l1, 'Network');
    const afterFirstDisable = _cdpSessions.get(55).domains.get('Network').size;
    await _disableCdpDomain(l2, 'Network');
    const afterSecondDisable = _cdpSessions.get(55).domains.has('Network');
    await _releaseCdp(l1);
    await _releaseCdp(l2);
    return { afterFirstDisable, afterSecondDisable };
  })()`, ctx);
  assert.equal(refCountResult.afterFirstDisable, 1);
  assert.equal(refCountResult.afterSecondDisable, false);
  const netEnables = cdpSent.filter(c => c.method === 'Network.enable');
  const netDisables = cdpSent.filter(c => c.method === 'Network.disable');
  assert.equal(netEnables.length, 1);
  assert.equal(netDisables.length, 1);

  // 9. _getAppState strips non-cloneable Vue globalProperties functions.
  const getAppStateSrc = vm.runInContext('_getAppState.toString()', ctx);
  const circular = {};
  circular.self = circular;
  const vueRealm = vm.createContext({
    window: { Vue: {}, __VUE_DEVTOOLS_GLOBAL_HOOK__: {} },
    document: {
      querySelectorAll: () => [{
        __vue_app__: {
          _instance: {
            appContext: { config: { globalProperties: { $router: { push() {} }, $circular: circular } } },
          },
        },
      }],
    },
  });
  const appState = vm.runInContext(`(${getAppStateSrc})('shallow')`, vueRealm);
  assert.equal(appState.framework, 'Vue');
  assert.deepEqual(Array.from(appState.vueInstance.globalPropertyKeys), ['$router', '$circular']);
  assert.equal('globalProperties' in appState.vueInstance, false);
  assert.doesNotThrow(() => JSON.stringify(appState));

  // 10. DevTools/network redaction removes query tokens & bearer credentials.
  const consoleEntry = vm.runInContext(
    `_devtoolsEventEntry({}, 'Runtime.consoleAPICalled', {
      type: 'log',
      args: [{ value: 'Bearer my-secret-token-123456' }],
      stackTrace: { callFrames: [{ url: 'https://allowed.example/app.js?api_key=SECRET123', lineNumber: 1, columnNumber: 1 }] },
    })`,
    ctx,
  );
  assert.doesNotMatch(consoleEntry.text, /my-secret-token-123456/);
  assert.doesNotMatch(consoleEntry.url, /SECRET123/);
});
