'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const REPO_ROOT = path.resolve(__dirname, '..');

test('client_log_relay formats printf placeholders without mangling URL escapes', () => {
  const source = fs.readFileSync(
    path.join(REPO_ROOT, 'frontend/src/runtime/sections/core/client_log_relay.js'),
    'utf8',
  );
  const forwarded = [];
  const fakeConsole = {
    log(...args) { forwarded.push(['log', args]); },
    info(...args) { forwarded.push(['info', args]); },
    warn(...args) { forwarded.push(['warn', args]); },
    error(...args) { forwarded.push(['error', args]); },
  };
  const runtimeScope = {};
  const ctx = {
    window: { addEventListener() {} },
    document: {},
    location: { href: 'http://127.0.0.1:15000/' },
    localStorage: { getItem() { return null; } },
    console: fakeConsole,
    runtimeScope,
    clientLogFlushBaseDelayMs: () => 15000,
    createClientLogFlushScheduler: () => ({ demand() {}, flushNow() {}, destroy() {} }),
  };
  vm.runInNewContext(source, ctx, { filename: 'client_log_relay.js' });

  fakeConsole.warn(
    '[Api] %s %s failed: %s [rid=%s]',
    'GET',
    '/api/v4/update/lifecycle-approvals/1?q=a%20b&r=100%25',
    'timeout',
    '12f110-332',
  );
  fakeConsole.info('count=%d int=%i float=%f obj=%o pct=%% tail', '42px', 7.9, 3.25, { ok: true }, 'extra');
  fakeConsole.log('%c[VLM-Restore] Recovering %d PDF(s)', 'color:#f59e0b', 2);
  fakeConsole.warn('GET /api/files/100%25foo?x=%2Fbar', 'ok');
  fakeConsole.warn('literal=%s', 'price $& $1 %s');
  fakeConsole.warn('[Api] %s %s failed', 'GET', '/api/v4/logs/client');

  const messages = Array.from(runtimeScope.__clientLogRelay._buf, (entry) => entry.msg);
  assert.deepEqual(messages, [
    '[Api] GET /api/v4/update/lifecycle-approvals/1?q=a%20b&r=100%25 failed: timeout [rid=12f110-332]',
    'count=42 int=7 float=3.25 obj={"ok":true} pct=% tail extra',
    '[VLM-Restore] Recovering 2 PDF(s)',
    'GET /api/files/100%25foo?x=%2Fbar ok',
    'literal=price $& $1 %s',
  ]);
  assert.equal(forwarded.length, 6);
});

test('conversation_turn_store onHealth uses requestConversationListRender and never hydrates passive health frames', () => {
  const source = fs.readFileSync(
    path.join(REPO_ROOT, 'frontend/src/runtime/sections/main/conversation_turn_store.js'),
    'utf8',
  );
  const start = source.indexOf('runtimeScope.renderAuthoritativeConversationSurface = function');
  const end = source.indexOf('(function installConversationTurnStore(global)');
  assert.ok(start > 0 && end > start, 'expected render helper declarations');
  const onHealthMatch = source.match(/onHealth\(conversationId, health\)\s*\{[\s\S]*?\n    \},/);
  assert.ok(onHealthMatch, 'expected onHealth(conversationId, health) handler');

  let listRenders = 0;
  let syncListRenders = 0;
  let surfaceRenders = 0;
  let hydrations = 0;
  const runtimeScope = {
    ConversationTurnStore: {
      findConversation: (id) => ({ id, _localOnly: false }),
      ensureRuntimeStore: () => ({ _snapshotLoaded: false, getState: () => ({ turnsById: {} }) }),
      hydrateConversation: () => { hydrations += 1; return Promise.resolve(); },
    },
  };
  const ctx = {
    runtimeScope,
    activeConvId: 'conv-1',
    conversations: [{ id: 'conv-1', _localOnly: false }],
    entityRecordKeys: Object.keys,
    _renderConversationSurfaceState: () => { surfaceRenders += 1; return true; },
    requestConversationListRender: () => { listRenders += 1; },
    renderConversationList: () => { syncListRenders += 1; },
    console: { warn() {} },
  };
  vm.runInNewContext(
    `${source.slice(start, end)}\nruntimeScope.__testOnHealth = ({ ${onHealthMatch[0]} }).onHealth;`,
    ctx,
  );

  for (const state of ['recovering', 'offline', 'connecting']) {
    runtimeScope.__testOnHealth('conv-1', { state });
  }
  assert.equal(listRenders, 3);
  assert.equal(syncListRenders, 0);
  assert.equal(surfaceRenders, 3);
  assert.equal(hydrations, 0);
});
