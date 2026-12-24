'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const { webcrypto } = require('node:crypto');
const { JSDOM } = require('jsdom');

const { loadBrowserWorker } = require('./support/browser_worker_loader.cjs');

const ROOT = path.resolve(__dirname, '..');
const EXT_DIR = path.join(ROOT, 'browser_extension');
const BACKGROUND_PATH = path.join(EXT_DIR, 'background.js');

function makeEvent() {
  const handlers = [];
  return {
    addListener(fn) { handlers.push(fn); },
    removeListener(fn) {
      const idx = handlers.indexOf(fn);
      if (idx >= 0) handlers.splice(idx, 1);
    },
    emit(...args) {
      for (const fn of [...handlers]) fn(...args);
    },
  };
}

async function flush(ticks = 25) {
  for (let i = 0; i < ticks; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

function createWorkerHarness(initialStorage = {}, options = {}) {
  const stored = JSON.parse(JSON.stringify(initialStorage));
  const pollRequests = [];
  const wsConnections = [];
  const onMessage = makeEvent();
  const onStartup = makeEvent();
  const onInstalled = makeEvent();

  const chrome = {
    debugger: {
      onEvent: makeEvent(),
      onDetach: makeEvent(),
      attach: async () => {},
      detach: async () => {},
      sendCommand: async () => ({}),
    },
    webNavigation: {
      onCommitted: makeEvent(),
      onHistoryStateUpdated: makeEvent(),
      onReferenceFragmentUpdated: makeEvent(),
    },
    tabs: {
      onCreated: makeEvent(),
      onRemoved: makeEvent(),
      onUpdated: makeEvent(),
      query: (_q, cb) => { if (cb) cb([]); return Promise.resolve([]); },
      get: async () => null,
      remove: async () => {},
    },
    scripting: {
      registerContentScripts: async () => {},
      executeScript: async () => [],
    },
    runtime: {
      getManifest: () => ({ version: '5.10.0' }),
      getURL: (rel) => rel,
      onInstalled,
      onStartup,
      onMessage,
      lastError: null,
      sendMessage(message, callback) {
        onMessage.emit(message, {}, (resp) => {
          const cloned = resp === undefined ? undefined : JSON.parse(JSON.stringify(resp));
          if (callback) callback(cloned);
        });
      },
    },
    alarms: { create() {}, onAlarm: makeEvent() },
    storage: {
      session: {
        async get() { return {}; },
        async set() {},
        async remove() {},
      },
      local: {
        get(keys, callback) {
          const list = Array.isArray(keys) ? keys : [keys];
          const data = Object.fromEntries(
            list.filter((key) => key in stored).map((key) => [key, JSON.parse(JSON.stringify(stored[key]))]),
          );
          if (callback) callback(data);
          return Promise.resolve(data);
        },
        set(values, callback) {
          for (const [k, v] of Object.entries(values)) {
            stored[k] = JSON.parse(JSON.stringify(v));
          }
          if (callback) callback();
          return Promise.resolve();
        },
      },
    },
    action: { setBadgeBackgroundColor() {}, setBadgeText() {} },
    webRequest: { onCompleted: makeEvent() },
  };

  class FakeWebSocket {
    constructor(url, protocols) {
      this.url = url;
      this.protocols = protocols;
      this.readyState = 1;
      this.sent = [];
      wsConnections.push(this);
      setImmediate(() => {
        if (this.onopen) this.onopen();
      });
    }
    send(payload) {
      const msg = JSON.parse(payload);
      this.sent.push(msg);
      if (msg.type === 'auth') {
        setImmediate(() => {
          if (this.onmessage) {
            this.onmessage({ data: JSON.stringify({ type: 'auth_ok', ok: true }) });
          }
        });
      }
    }
    close() {
      this.readyState = 3;
    }
  }

  const context = vm.createContext({
    chrome,
    console: { log() {}, warn() {}, error() {} },
    crypto: webcrypto,
    navigator: { userAgent: 'Chrome/140' },
    URL,
    AbortController,
    TextEncoder,
    TextDecoder,
    Uint8Array,
    setTimeout: () => 1,
    clearTimeout: () => {},
    WebSocket: options.enableWs ? FakeWebSocket : undefined,
    fetch: async (url, reqOpts = {}) => {
      if (url === 'bridge_preseed.json') {
        if (options.preseed) {
          return { ok: true, json: async () => options.preseed };
        }
        return { ok: false, status: 404 };
      }
      if (String(url).endsWith('/api/health')) {
        return { ok: true, status: 200, json: async () => ({ ok: true, version: '0.20.0' }) };
      }
      if (String(url).endsWith('/api/browser/poll')) {
        pollRequests.push({
          url: String(url),
          headers: { ...(reqOpts.headers || {}) },
        });
        return { ok: true, status: 200, json: async () => ({ commands: [] }) };
      }
      return { ok: false, status: 404 };
    },
  });

  loadBrowserWorker(context, BACKGROUND_PATH);

  const sendMessage = (message) => new Promise((resolve) => {
    chrome.runtime.sendMessage(message, resolve);
  });

  return {
    chrome,
    context,
    stored,
    pollRequests,
    wsConnections,
    sendMessage,
    stop() {
      vm.runInContext('stopPolling();', context);
    },
  };
}

test('manifest.json declares exact 12 permissions matching manifest.store.json with zero dead permissions', () => {
  const shipped = JSON.parse(fs.readFileSync(path.join(EXT_DIR, 'manifest.json'), 'utf8'));
  const store = JSON.parse(fs.readFileSync(path.join(ROOT, 'docs/chrome-web-store/manifest.store.json'), 'utf8'));

  const deadPermissions = [
    'activeTab',
    'clipboardRead',
    'clipboardWrite',
    'declarativeNetRequest',
    'management',
    'offscreen',
  ];
  for (const perm of deadPermissions) {
    assert.equal(shipped.permissions.includes(perm), false, `dead permission must be removed: ${perm}`);
  }
  assert.equal(shipped.permissions.length, 12);
  assert.deepEqual([...shipped.permissions].sort(), [...store.permissions].sort());
});

test('cross-server switch isolates X-Bridge-Secret per origin and migrates legacy flat bridgeSecret', async () => {
  const harness = createWorkerHarness({
    clientId: 'device-1',
    serverUrl: 'https://server-a.invalid/proxy/15000',
    bridgeSecret: 'tofu_live_secret_A',
  });
  try {
    await flush();

    // Legacy flat bridgeSecret migrated to Server A's origin and sent to Server A.
    assert.equal(
      harness.stored.bridgeSecretsByOrigin['https://server-a.invalid'],
      'tofu_live_secret_A',
    );
    const initialPollsA = harness.pollRequests.filter((r) => r.url.startsWith('https://server-a.invalid/'));
    assert.ok(initialPollsA.length >= 1, 'Server A should receive initial poll');
    assert.equal(initialPollsA[0].headers['X-Bridge-Secret'], 'tofu_live_secret_A');

    // Switch to Server B: Server A's secret MUST NOT leak to Server B!
    harness.pollRequests.length = 0;
    const switchB = await harness.sendMessage({ type: 'setServer', url: 'https://server-b.invalid' });
    await flush();
    assert.equal(switchB.ok, true);
    assert.equal(switchB.hasBridgeSecret, false);
    assert.equal(harness.stored.bridgeSecret, '', 'legacy unscoped bridgeSecret must be cleared for origin B');
    assert.equal(
      harness.stored.bridgeSecretsByOrigin['https://server-a.invalid'],
      'tofu_live_secret_A',
      'Server A secret must remain preserved in origin map',
    );
    const pollsB = harness.pollRequests.filter((r) => r.url.startsWith('https://server-b.invalid/'));
    assert.ok(pollsB.length >= 1, 'Server B should be polled after switch');
    for (const req of pollsB) {
      assert.equal(req.headers['X-Bridge-Secret'], undefined, 'Server A secret must never be sent to Server B');
    }

    // Save Server B's own secret: isolated to origin B.
    harness.pollRequests.length = 0;
    const setB = await harness.sendMessage({ type: 'setBridgeSecret', secret: 'tofu_live_secret_B' });
    await flush();
    assert.deepEqual(setB, { ok: true, hasBridgeSecret: true });
    assert.equal(harness.stored.bridgeSecretsByOrigin['https://server-b.invalid'], 'tofu_live_secret_B');
    assert.equal(harness.stored.bridgeSecretsByOrigin['https://server-a.invalid'], 'tofu_live_secret_A');
    const authedPollsB = harness.pollRequests.filter((r) => r.url.startsWith('https://server-b.invalid/'));
    assert.ok(authedPollsB.length >= 1);
    assert.equal(authedPollsB.at(-1).headers['X-Bridge-Secret'], 'tofu_live_secret_B');

    // Switch back to Server A: restores Server A's secret and never sends B's secret!
    harness.pollRequests.length = 0;
    const switchBackA = await harness.sendMessage({ type: 'setServer', url: 'https://server-a.invalid/proxy/15000' });
    await flush();
    assert.equal(switchBackA.ok, true);
    assert.equal(switchBackA.hasBridgeSecret, true);
    assert.equal(harness.stored.bridgeSecret, 'tofu_live_secret_A');
    const returnPollsA = harness.pollRequests.filter((r) => r.url.startsWith('https://server-a.invalid/'));
    assert.ok(returnPollsA.length >= 1);
    assert.equal(returnPollsA.at(-1).headers['X-Bridge-Secret'], 'tofu_live_secret_A');

    // Clear secret on Server A: removes only origin A, keeping origin B intact.
    const clearA = await harness.sendMessage({ type: 'setBridgeSecret', secret: '' });
    await flush();
    assert.deepEqual(clearA, { ok: true, hasBridgeSecret: false });
    assert.equal(harness.stored.bridgeSecretsByOrigin['https://server-a.invalid'], undefined);
    assert.equal(harness.stored.bridgeSecretsByOrigin['https://server-b.invalid'], 'tofu_live_secret_B');
    assert.equal(harness.stored.bridgeSecret, '');
  } finally {
    harness.stop();
  }
});

test('preseed adoption does not leak a foreign origin preseed secret onto an already configured server', async () => {
  const harness = createWorkerHarness(
    {
      clientId: 'device-2',
      serverUrl: 'https://already-configured.invalid',
    },
    {
      preseed: {
        serverUrl: 'https://other-package.invalid',
        bridgeSecret: 'tofu_live_foreign_preseed',
      },
    },
  );
  try {
    await flush();
    const status = await harness.sendMessage({ type: 'getStatus' });
    assert.equal(status.serverUrl, 'https://already-configured.invalid');
    assert.equal(status.hasBridgeSecret, false);
    for (const req of harness.pollRequests) {
      assert.equal(req.headers['X-Bridge-Secret'], undefined);
    }
  } finally {
    harness.stop();
  }
});

test('savedServers is bounded to 8 deduped entries and popup switcher, transport badge, and secret feedback work', async () => {
  const harness = createWorkerHarness(
    {
      clientId: 'device-3',
      serverUrl: 'https://home-1.invalid',
      bridgeSecretsByOrigin: { 'https://home-1.invalid': 'tofu_live_home1' },
      bridgeSecret: 'tofu_live_home1',
    },
    { enableWs: true },
  );

  try {
    await flush();
    // Save 9 more servers (total 10) -> bounded to 8, most recent first.
    for (let i = 2; i <= 10; i += 1) {
      const resp = await harness.sendMessage({ type: 'setServer', url: `https://home-${i}.invalid` });
      assert.equal(resp.ok, true);
    }
    // Switch back to home-1 so it moves to the front and connects over WS with its secret.
    const back1 = await harness.sendMessage({ type: 'setServer', url: 'https://home-1.invalid' });
    await flush();
    assert.equal(back1.ok, true);
    assert.equal(back1.savedServers.length, 8);
    assert.equal(back1.savedServers[0], 'https://home-1.invalid');
    assert.equal(back1.savedServers[1], 'https://home-10.invalid');
    assert.equal(new Set(back1.savedServers).size, 8);
    assert.deepEqual(harness.stored.savedServers, back1.savedServers);

    const statusWs = await harness.sendMessage({ type: 'getStatus' });
    assert.equal(statusWs.connected, true);
    assert.equal(statusWs.transport, 'ws');

    // Mount real popup.html + popup.js in JSDOM.
    const dom = new JSDOM(fs.readFileSync(path.join(EXT_DIR, 'popup.html'), 'utf8'), {
      url: 'https://extension.invalid/popup.html',
      runScripts: 'outside-only',
    });
    const { window } = dom;
    window.chrome = harness.chrome;
    window.setInterval = () => 0;
    window.setTimeout = () => 0;
    window.eval(fs.readFileSync(path.join(EXT_DIR, 'popup.js'), 'utf8'));
    await flush();

    // Transport badge shows WebSocket while connected over WS.
    const transportBadge = window.document.getElementById('transportBadge');
    assert.equal(transportBadge.style.display, '');
    assert.equal(transportBadge.textContent, 'WebSocket');

    // Saved servers dropdown renders all 8 saved servers.
    const savedRow = window.document.getElementById('savedServersRow');
    const savedSelect = window.document.getElementById('savedServersSelect');
    assert.equal(savedRow.style.display, '');
    assert.equal(savedSelect.options.length, 8);
    assert.equal(savedSelect.value, 'https://home-1.invalid');

    // Secret placeholder indicates configured secret on home-1.
    const secretInput = window.document.getElementById('bridgeSecret');
    const saveSecretBtn = window.document.getElementById('saveSecretBtn');
    const secretNote = window.document.getElementById('secretNote');
    assert.match(secretInput.placeholder, /configured/i);

    // Quick-switch via dropdown to home-10 (which has no secret -> HTTP Poll).
    savedSelect.value = 'https://home-10.invalid';
    savedSelect.dispatchEvent(new window.Event('change'));
    await flush();
    assert.equal(window.document.getElementById('serverUrl').value, 'https://home-10.invalid');
    assert.match(secretInput.placeholder, /paste an agents:bridge key/i);

    // Refresh popup status: home-10 has no secret so transport falls back to HTTP Poll.
    const statusPoll = await harness.sendMessage({ type: 'getStatus' });
    assert.equal(statusPoll.connected, true);
    assert.equal(statusPoll.transport, 'poll');
    // Re-open popup or trigger updateStatus by clicking toggle twice? Just reload a fresh popup to verify HTTP Poll badge.
    const dom2 = new JSDOM(fs.readFileSync(path.join(EXT_DIR, 'popup.html'), 'utf8'), {
      url: 'https://extension.invalid/popup.html',
      runScripts: 'outside-only',
    });
    dom2.window.chrome = harness.chrome;
    dom2.window.setInterval = () => 0;
    dom2.window.setTimeout = () => 0;
    dom2.window.eval(fs.readFileSync(path.join(EXT_DIR, 'popup.js'), 'utf8'));
    await flush();
    assert.equal(dom2.window.document.getElementById('transportBadge').textContent, 'HTTP Poll');
    dom2.window.close();

    // Save a secret on home-10 -> placeholder immediately updates to configured + feedback shown.
    secretInput.value = 'tofu_live_home10';
    saveSecretBtn.click();
    await flush();
    assert.equal(secretInput.value, '');
    assert.match(secretInput.placeholder, /configured/i);
    assert.match(secretNote.textContent, /saved/i);

    // Clear secret on home-10 -> placeholder immediately resets + feedback shown.
    secretInput.value = '';
    saveSecretBtn.click();
    await flush();
    assert.match(secretInput.placeholder, /paste an agents:bridge key/i);
    assert.match(secretNote.textContent, /cleared/i);

    // Worker unavailable (chrome.runtime.lastError): saveSecretBtn surfaces error cleanly.
    const origSend = harness.chrome.runtime.sendMessage;
    harness.chrome.runtime.sendMessage = (_msg, cb) => {
      harness.chrome.runtime.lastError = { message: 'Receiving end does not exist.' };
      cb(undefined);
      harness.chrome.runtime.lastError = null;
    };
    secretInput.value = 'tofu_live_retry';
    saveSecretBtn.click();
    await flush();
    assert.match(secretNote.textContent, /Service worker inactive/i);
    assert.equal(saveSecretBtn.disabled, false);
    harness.chrome.runtime.sendMessage = origSend;

    window.close();
  } finally {
    harness.stop();
  }
});
