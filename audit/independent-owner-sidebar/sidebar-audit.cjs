#!/usr/bin/env node
'use strict';
/* Offline independent audit of the classic presence adapter + actual sidebar owner.
 * Only source from the two pinned Git trees is compiled.  fetch is replaced before
 * the application modules are loaded and rejects every unexpected URL.  Router and
 * conversation-group neighbors are inert stubs; the retained presence adapter,
 * surface, read-join, endpoint facade and HTTP transport are production code.
 * Synthetic data only.  No installer, server, browser or user store is used.
 */
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const Module = require('node:module');
const cp = require('node:child_process');
const esbuild = require('esbuild');
const { JSDOM } = require('jsdom');

const REVISIONS = {
  candidate: 'a6ff46ec93155332991e34e5b3e4d06c5345900e',
  old: 'b60c9dbdebfa7ad174dd14752caec10a8103411d',
};
const which = process.argv[2];
if (!REVISIONS[which]) throw new Error('Usage: node audit/independent-owner-sidebar/sidebar-audit.cjs candidate|old');
const rev = cp.execFileSync('git', ['rev-parse', '--verify', `${REVISIONS[which]}^{commit}`], { encoding: 'utf8' }).trim();
assert.equal(rev, REVISIONS[which]);
const scratch = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), 'independent-sidebar-'));
const archive = cp.execFileSync('git', ['archive', rev, 'frontend/src'], { maxBuffer: 300 * 1024 * 1024 });
const untar = cp.spawnSync('tar', ['-x', '-C', scratch], { input: archive, maxBuffer: 10 * 1024 * 1024 });
if (untar.status !== 0) throw new Error(`tar failed: ${untar.stderr}`);
const src = path.join(scratch, 'frontend/src');
const importAt = rel => JSON.stringify(path.join(src, rel));
const bundle = esbuild.buildSync({
  stdin: { contents: `
    export {createProjectCoordinationSurface} from ${importAt('features/project-coordination-surface.ts')};
    export {createSameTaskReadJoin} from ${importAt('features/project-coordination-read-join.ts')};
    export {createProjectEndpoints} from ${importAt('api/endpoint-registry/project.ts')};
    export {createEndpointPorts} from ${importAt('api/endpoint-registry/ports.ts')};
    export {apiTransport} from ${importAt('api/transport.ts')};
    export {t} from ${importAt('i18n/index.ts')};`, resolveDir: src },
  bundle: true, write: false, platform: 'node', format: 'cjs', target: 'node22', loader: { '.css': 'empty' },
  nodePaths: [path.join(process.cwd(), 'node_modules')], logLevel: 'silent',
}).outputFiles[0].text;
const presence = fs.readFileSync(path.join(src, 'runtime/sections/presence.js'), 'utf8');
console.log(`revision=${rev} kind=${which}`);
console.log(`node=${process.version} jsdom=${require('jsdom/package.json').version} esbuild=${require('esbuild/package.json').version}`);
console.log('owners=git-tree presence.js, project-coordination-surface.ts, project-coordination-read-join.ts, project endpoint facade, HTTP transport');
console.log('boundary=synthetic fetch+DOM; Router and conversation-group neighbors stubbed; no real network');

const P = '/audit-synthetic/A', Q = '/audit-synthetic/B';
const binding = (projectPath = P, id = 'synthetic-lead-A', revision = 1) => ({
  projectPath, conversationId: id, revision, availability: 'available',
  capabilities: { assign: false, sendMessage: false, steerSubagent: false },
});
const progress = (projectPath = P, id = 'synthetic-lead-A', revision = 1, tasks = [{ title: 'SYNTHETIC-TASK', status: 'in_progress' }]) => ({
  projectPath, conversationId: id, bindingRevision: revision,
  board: { revision: 1, updatedAt: 1, summary: 'SYNTHETIC-BOARD', tasks },
});
const report = (projectPath = P, id = 'synthetic-lead-A', revision = 1, unread = false) => ({
  projectPath, conversationId: id, bindingRevision: revision, unread,
  latest: unread ? { turnId: 'synthetic-turn', title: 'SYNTHETIC-REPORT-SECRET' } : null,
});
const success = data => new Response(JSON.stringify({ meta: {}, data }), { status: 200, headers: { 'content-type': 'application/json' } });
const failure = status => new Response(JSON.stringify({ error: { code: 'synthetic_error', message: `synthetic HTTP ${status}` } }), {
  status, headers: { 'content-type': 'application/json' },
});
const tick = () => new Promise(resolve => setImmediate(resolve));
async function drain() { for (let i = 0; i < 24; i++) await tick(); }

function deferred(slots) {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  // Some slots are created before a request is issued. Observe teardown errors
  // even for unused slots; this does not alter the promise returned to fetch.
  promise.catch(() => {});
  const slot = { promise, resolve, reject, settled: false,
    finish(response) { if (!slot.settled) { slot.settled = true; resolve(response); } },
    cancel() { if (!slot.settled) { slot.settled = true; reject(new Error('synthetic harness cleanup')); } },
  };
  slots.push(slot);
  return slot;
}

async function harness(initialHandlers = {}, options = {}) {
  const saved = {};
  const replace = (key, value) => {
    saved[key] = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  };
  const dom = new JSDOM('<!doctype html><html><body><div id="convList"></div><div id="presenceStrip"></div></body></html>',
    { url: 'https://synthetic.invalid/', pretendToBeVisual: true });
  for (const key of ['window', 'document', 'navigator', 'localStorage', 'sessionStorage', 'HTMLElement', 'Element', 'Node',
    'Event', 'CustomEvent', 'KeyboardEvent', 'MouseEvent', 'MutationObserver', 'DOMException']) replace(key, dom.window[key]);
  const slots = [], requests = [], settlements = [], navigated = [], subscriptions = new Set(), reconnects = new Set();
  let handlers = initialHandlers, currentPath = P, active = options.active || null;
  const kindFor = endpoint => ({
    '/api/v4/project/coordination': 'binding',
    '/api/v4/project/coordination/progress': 'progress',
    '/api/v4/project/coordination/reports': 'reports',
    '/api/v4/project/coordination/conversations': 'conversations',
  })[endpoint];
  replace('fetch', (input, init = {}) => {
    const url = new URL(String(input), 'https://synthetic.invalid');
    const kind = kindFor(url.pathname);
    if (url.origin !== 'https://synthetic.invalid' || !kind || (init.method && init.method !== 'GET')) {
      return Promise.reject(new Error(`forbidden unexpected synthetic HTTP request: ${init.method || 'GET'} ${url.href}`));
    }
    const context = { kind, path: url.searchParams.get('path'), signal: init.signal };
    requests.push(context);
    const defaults = {
      binding: () => success(binding(context.path, context.path === Q ? 'synthetic-lead-B' : 'synthetic-lead-A')),
      progress: () => success(progress(context.path, context.path === Q ? 'synthetic-lead-B' : 'synthetic-lead-A')),
      reports: () => success(report(context.path, context.path === Q ? 'synthetic-lead-B' : 'synthetic-lead-A')),
      conversations: () => success({ conversations: [], nextCursor: null, coverage: 'complete' }),
    };
    let result;
    try { result = Promise.resolve((handlers[kind] || defaults[kind])(context)); }
    catch (error) { result = Promise.reject(error); }
    if (options.ignoreAbort || !init.signal) return result;
    // Default fake HTTP behaves like fetch: abortion rejects the pending read.
    return new Promise((resolve, reject) => {
      const aborted = () => reject(init.signal.reason || new DOMException('aborted', 'AbortError'));
      if (init.signal.aborted) aborted();
      else init.signal.addEventListener('abort', aborted, { once: true });
      result.then(value => { init.signal.removeEventListener('abort', aborted); resolve(value); },
        error => { init.signal.removeEventListener('abort', aborted); reject(error); });
    });
  });
  const module = new Module(path.join(scratch, `synthetic-${which}.cjs`));
  module.filename = path.join(scratch, `synthetic-${which}.cjs`);
  module.paths = Module._nodeModulePaths(process.cwd());
  module._compile(bundle, module.filename);
  const api = module.exports.createProjectEndpoints(module.exports.createEndpointPorts(module.exports.apiTransport, () => 'en'));
  // Observe real facade promise settlement, without changing returned values/errors.
  for (const [method, kind] of [['coordination', 'binding'], ['coordinatorProgress', 'progress'], ['coordinatorReports', 'reports']]) {
    const original = api[method];
    api[method] = (...args) => original(...args).then(value => {
      settlements.push({ kind, status: 'ok' }); return value;
    }, error => { settlements.push({ kind, status: error.status || 0, code: error.code }); throw error; });
  }
  const runtime = {};
  const routerStub = `
    const createGlobalRouterEntry = () => ({ refresh() {}, destroy() {}, home() { return ''; }, conversationId() { return ''; } });
    const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return ''; }, conversationId() { return ''; } });
    const mergeConversationCatalogRows = () => {};
    const renderConversationList = () => {};
    const conversations = [];
  `;
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'pushOnReconnect',
    'createProjectCoordinationSurface', 'createSameTaskReadJoin', 'openProjectCoordinationWorkspace',
    'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation',
    '_projectConversationNavigation', 'createCoordinatorConversationGroups',
    routerStub + presence)(runtime,
    (_topic, _all, fn) => subscriptions.add(fn), (_topic, _all, fn) => subscriptions.delete(fn),
    fn => { reconnects.add(fn); return () => reconnects.delete(fn); },
    module.exports.createProjectCoordinationSurface, module.exports.createSameTaskReadJoin, async () => {},
    () => active, { project: api }, () => [{ id: 'synthetic-folder', projectPaths: [currentPath] }],
    () => 'synthetic-folder', id => navigated.push(id), { checkpoint: () => () => true },
    () => ({ refresh() {}, destroy() {} }));
  const host = () => document.getElementById('projectCoordinatorEntry');
  return {
    requests, settlements, navigated, slots, runtime, host,
    defer: () => deferred(slots),
    setHandlers(value) { handlers = value; },
    setPath(value) { currentPath = value; runtime.presenceRefresh(); },
    setActive(value) { active = value; runtime.presenceRefresh(); },
    push() { for (const fn of [...subscriptions]) fn(); },
    reconnect() { for (const fn of [...reconnects]) fn(); },
    row: () => host().querySelector('.coordination-leader'),
    meta: () => host().querySelector('.coordination-leader-meta')?.textContent,
    close: async () => {
      window.dispatchEvent(new Event('pagehide'));
      for (const slot of slots) slot.cancel();
      await drain();
      dom.window.close();
      for (const [key, descriptor] of Object.entries(saved)) {
        if (descriptor) Object.defineProperty(globalThis, key, descriptor);
        else delete globalThis[key];
      }
    },
  };
}

const tests = [];
function test(name, fn) { tests.push([name, fn]); }

// Await a settled board independently of a hung report; no wall-clock timeout is used.
test('ready binding+board paint while report hangs; preserve focus and identity on identical refresh', async () => {
  const slots = [], reportSlot = deferred(slots), progressSlot = deferred(slots);
  const h = await harness({ reports: () => reportSlot.promise, progress: () => progressSlot.promise });
  h.slots.push(...slots);
  try {
    await drain();
    let initial = h.row();
    assert.equal(initial.dataset.coordinatorId, 'synthetic-lead-A');
    assert.equal(initial.getAttribute('role'), 'button');
    initial.focus();
    progressSlot.finish(success(progress()));
    await drain();
    assert.equal(h.meta(), 'coordinatorProgress.sidebar.active', `actual headline=${h.meta()}`);
    const painted = h.row();
    assert.equal(document.activeElement, painted, 'focus should follow repaint');
    painted.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    assert.deepEqual(h.navigated, ['synthetic-lead-A']);
    const projectedBefore = painted.outerHTML;
    reportSlot.finish(success(report()));
    await drain();
    const afterReport = h.row();
    console.log('OBS silent report completion:', JSON.stringify({ sameNode: afterReport === painted,
      sameMarkup: afterReport.outerHTML === projectedBefore, focusOnCurrentRow: document.activeElement === afterReport }));
    assert.equal(afterReport.outerHTML, projectedBefore, 'non-unread report has no visible DOM change');
    assert.equal(document.activeElement, afterReport, 'focus should follow the silent repaint');
    assert.equal(afterReport, painted, 'identical visible projection should retain row identity');
    assert.equal(document.activeElement, painted);
  } finally { await h.close(); }
});

test('ready binding is recognized by retained identity bridge while report remains pending', async () => {
  const slots = [], delayed = deferred(slots);
  const h = await harness({ reports: () => delayed.promise });
  h.slots.push(...slots);
  try {
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-A');
    assert.equal(h.row().getAttribute('role'), 'button');
    assert.equal(h.settlements.filter(s => s.kind === 'binding').at(-1)?.status, 'ok');
    assert.equal(h.settlements.filter(s => s.kind === 'progress').at(-1)?.status, 'ok');
    assert.equal(h.settlements.filter(s => s.kind === 'reports').length, 0);
    assert.equal(h.runtime.isCoordinatorConversation('synthetic-lead-A'), true,
      'retained owner identity must match its already-painted binding');
  } finally { await h.close(); }
});

test('active Coordinator conversation stays recognized while report remains pending', async () => {
  const slots = [], delayed = deferred(slots);
  const h = await harness({ reports: () => delayed.promise });
  h.slots.push(...slots);
  try {
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-A');
    h.setActive({ id: 'synthetic-lead-A', projectPath: P });
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-A');
    assert.equal(h.settlements.filter(s => s.kind === 'reports').length, 0);
    assert.equal(h.runtime.isCoordinatorConversation('synthetic-lead-A'), true,
      'active leader should not lose Coordinator classification due to another pending read');
  } finally { await h.close(); }
});

// The preceding active-switch test preserved a faulty count assertion: the old
// report does settle as aborted during the switch.  Start active to avoid an old
// generation and test the actual active identity separately.
test('already-active Coordinator is recognized while its one report read is pending', async () => {
  const slots = [], delayed = deferred(slots);
  const h = await harness({ reports: () => delayed.promise }, { active: { id: 'synthetic-lead-A', projectPath: P } });
  h.slots.push(...slots);
  try {
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-A');
    assert.equal(h.settlements.filter(s => s.kind === 'binding').at(-1)?.status, 'ok');
    assert.equal(h.settlements.filter(s => s.kind === 'progress').at(-1)?.status, 'ok');
    assert.equal(h.settlements.filter(s => s.kind === 'reports').length, 0);
    assert.equal(h.runtime.isCoordinatorConversation('synthetic-lead-A'), true,
      'active leader must retain Coordinator classification while report is pending');
  } finally { await h.close(); }
});

test('retained identity bridge recognizes binding after report settles', async () => {
  const h = await harness();
  try {
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-A');
    assert.equal(h.runtime.isCoordinatorConversation('synthetic-lead-A'), true);
  } finally { await h.close(); }
});

test('report 500 is explicit while valid binding and progress stay usable', async () => {
  const h = await harness({ reports: () => failure(500) });
  try {
    await drain();
    assert.equal(h.meta(), 'coordinatorProgress.sidebar.active');
    const warning = h.host().querySelector('.coordination-read-error[data-kind="report"]');
    assert.ok(warning, `report error must be visible: ${h.host().innerHTML}`);
    assert.equal(warning.getAttribute('role'), 'status');
    h.row().click();
    assert.deepEqual(h.navigated, ['synthetic-lead-A']);
  } finally { await h.close(); }
});

test('initial binding 500 paints a retry despite hanging progress and reports', async () => {
  const slots = [], progressSlot = deferred(slots), reportSlot = deferred(slots);
  const h = await harness({ binding: () => failure(500), progress: () => progressSlot.promise, reports: () => reportSlot.promise });
  h.slots.push(...slots);
  try {
    await drain();
    assert.notEqual(h.meta(), 'common.loading', `actual headline=${h.meta()}`);
    const warning = h.host().querySelector('.coordination-read-error');
    assert.ok(warning, `binding error must be visible: ${h.host().innerHTML}`);
    assert.ok(warning.querySelector('button'));
    assert.notEqual(h.row().getAttribute('role'), 'button');
    h.row().click();
    assert.deepEqual(h.navigated, []);
  } finally { await h.close(); }
});

for (const status of [401, 403]) test(`binding HTTP ${status} removes old visible and keyboard/click navigation before other reads settle`, async () => {
  const h = await harness();
  try {
    await drain();
    assert.equal(h.meta(), 'coordinatorProgress.sidebar.active');
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-A');
    h.row().focus();
    const progressSlot = h.defer(), reportSlot = h.defer();
    h.setHandlers({ binding: () => failure(status), progress: () => progressSlot.promise, reports: () => reportSlot.promise });
    h.push();
    await drain();
    const row = h.row();
    assert.notEqual(row?.dataset.coordinatorId, 'synthetic-lead-A', `stale row survives HTTP ${status}: ${h.host().innerHTML}`);
    assert.notEqual(row?.getAttribute('role'), 'button');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    assert.ok(!h.host().innerHTML.includes('SYNTHETIC-BOARD'));
    row?.click();
    row?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    assert.deepEqual(h.navigated, []);
    const warning = h.host().querySelector('.coordination-read-error');
    assert.ok(warning && warning.querySelector('button'));
    assert.equal(document.activeElement, warning.querySelector('button'), 'focus moves from revoked row to retry');
  } finally { await h.close(); }
});

for (const status of [401, 403]) test(`binding HTTP ${status} blocks clicking the currently displayed stale row`, async () => {
  const h = await harness();
  try {
    await drain();
    const slowProgress = h.defer(), slowReport = h.defer();
    h.setHandlers({ binding: () => failure(status), progress: () => slowProgress.promise, reports: () => slowReport.promise });
    h.push(); await drain();
    assert.equal(h.settlements.filter(s => s.kind === 'binding').at(-1)?.status, status);
    h.row().click();
    assert.deepEqual(h.navigated, [], 'revoked row must not navigate even when clicked');
  } finally { await h.close(); }
});

for (const status of [401, 403]) test(`report HTTP ${status} clears previously visible report even while progress hangs`, async () => {
  const h = await harness({ reports: () => success(report(P, 'synthetic-lead-A', 1, true)) });
  try {
    await drain();
    assert.equal(h.meta(), 'SYNTHETIC-REPORT-SECRET');
    const stalled = h.defer();
    h.setHandlers({ progress: () => stalled.promise, reports: () => failure(status) });
    h.push();
    await drain();
    assert.equal(h.settlements.filter(s => s.kind === 'reports').at(-1)?.status, status,
      'the real HTTP facade has already settled the denied report');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'), `denied old report remains visible: ${h.host().innerHTML}`);
    assert.ok(h.host().querySelector('.coordination-read-error[data-kind="report"]'), 'report denial must be explicit');
  } finally { await h.close(); }
});

test('report 403 eventually clears old report after stalled progress settles', async () => {
  const h = await harness({ reports: () => success(report(P, 'synthetic-lead-A', 1, true)) });
  try {
    await drain();
    assert.equal(h.meta(), 'SYNTHETIC-REPORT-SECRET');
    const stalled = h.defer();
    h.setHandlers({ progress: () => stalled.promise, reports: () => failure(403) });
    h.push(); await drain();
    assert.equal(h.settlements.filter(s => s.kind === 'reports').at(-1)?.status, 403);
    stalled.finish(success(progress())); await drain();
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    assert.ok(h.host().querySelector('.coordination-read-error[data-kind="report"]'));
    assert.equal(h.row().getAttribute('role'), 'button');
  } finally { await h.close(); }
});

for (const status of [401, 403]) test(`progress HTTP ${status} hides old board while report hangs`, async () => {
  const h = await harness();
  try {
    await drain();
    assert.ok(h.row().title.includes('SYNTHETIC-BOARD'));
    const stalled = h.defer();
    h.setHandlers({ progress: () => failure(status), reports: () => stalled.promise });
    h.push(); await drain();
    assert.equal(h.settlements.filter(s => s.kind === 'progress').at(-1)?.status, status);
    assert.equal(h.meta(), 'projectCoordination.boardUnavailable');
    assert.ok(!h.row().title.includes('SYNTHETIC-BOARD'));
  } finally { await h.close(); }
});

for (const status of [401, 403]) test(`binding HTTP ${status} hides earlier unread content before authorizing a new owner`, async () => {
  const h = await harness({ reports: () => success(report(P, 'synthetic-lead-A', 1, true)) });
  try {
    await drain();
    assert.equal(h.meta(), 'SYNTHETIC-REPORT-SECRET');
    const deniedProgress = h.defer(), deniedReport = h.defer();
    h.setHandlers({ binding: () => failure(status), progress: () => deniedProgress.promise, reports: () => deniedReport.promise });
    h.push();
    await drain();
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    assert.notEqual(h.row()?.dataset.coordinatorId, 'synthetic-lead-A');
    const newProgress = h.defer(), newReport = h.defer();
    h.setHandlers({ binding: () => success(binding(P, 'synthetic-lead-new', 2)),
      progress: () => newProgress.promise, reports: () => newReport.promise });
    h.push();
    await drain();
    assert.equal(h.row()?.dataset.coordinatorId, 'synthetic-lead-new');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    deniedProgress.finish(success(progress())); deniedReport.finish(success(report(P, 'synthetic-lead-A', 1, true)));
    await drain();
    assert.equal(h.row()?.dataset.coordinatorId, 'synthetic-lead-new');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    h.row().click(); assert.deepEqual(h.navigated, ['synthetic-lead-new']);
  } finally { await h.close(); }
});

test('normal empty board differs from failed progress', async () => {
  const h = await harness({ progress: () => success(progress(P, 'synthetic-lead-A', 1, [])) });
  try {
    await drain();
    assert.equal(h.meta(), 'projectCoordination.sidebarIdle');
    h.setHandlers({ progress: () => failure(500) });
    h.push();
    await drain();
    assert.equal(h.meta(), 'projectCoordination.boardUnavailable');
    assert.equal(h.row().getAttribute('role'), 'button');
  } finally { await h.close(); }
});

test('cross-project progress and report with same leader/revision are rejected', async () => {
  const h = await harness({ progress: () => success(progress(Q)), reports: () => success(report(Q, 'synthetic-lead-A', 1, true)) });
  try {
    await drain();
    assert.equal(h.meta(), 'projectCoordination.boardUnavailable');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    assert.ok(h.host().querySelector('.coordination-read-error[data-kind="report"]'));
  } finally { await h.close(); }
});

test('fast project switch fences old responses even when fake HTTP ignores abort', async () => {
  const slots = [], slowBinding = deferred(slots), slowProgress = deferred(slots), slowReport = deferred(slots);
  const h = await harness({
    binding: ({ path: p }) => p === P ? slowBinding.promise : success(binding(Q, 'synthetic-lead-B')),
    progress: ({ path: p }) => p === P ? slowProgress.promise : success(progress(Q, 'synthetic-lead-B')),
    reports: ({ path: p }) => p === P ? slowReport.promise : success(report(Q, 'synthetic-lead-B')),
  }, { ignoreAbort: true });
  h.slots.push(...slots);
  try {
    await drain();
    h.setPath(Q);
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-B');
    assert.equal(h.meta(), 'coordinatorProgress.sidebar.active');
    const current = h.row();
    slowBinding.finish(success(binding())); slowProgress.finish(success(progress())); slowReport.finish(success(report(P, 'synthetic-lead-A', 1, true)));
    await drain();
    assert.equal(h.row(), current);
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-lead-B');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    h.row().click();
    assert.deepEqual(h.navigated, ['synthetic-lead-B']);
  } finally { await h.close(); }
});

test('fast conversation switch in same project fences earlier generation', async () => {
  let generation = 0;
  const slots = [], oldBinding = deferred(slots), oldProgress = deferred(slots), oldReport = deferred(slots);
  const h = await harness({
    binding: () => generation === 0 ? oldBinding.promise : success(binding(P, 'synthetic-new-owner', 2)),
    progress: () => generation === 0 ? oldProgress.promise : success(progress(P, 'synthetic-new-owner', 2)),
    reports: () => generation === 0 ? oldReport.promise : success(report(P, 'synthetic-new-owner', 2)),
  }, { ignoreAbort: true });
  h.slots.push(...slots);
  try {
    await drain();
    generation = 1;
    h.setActive({ id: 'synthetic-new-conversation', projectPath: P });
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-new-owner');
    const current = h.row();
    oldBinding.finish(success(binding())); oldProgress.finish(success(progress())); oldReport.finish(success(report(P, 'synthetic-lead-A', 1, true)));
    await drain();
    assert.equal(h.row(), current);
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-new-owner');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    h.row().click();
    assert.deepEqual(h.navigated, ['synthetic-new-owner']);
  } finally { await h.close(); }
});

test('identical completed push retains sidebar node and focus', async () => {
  const h = await harness();
  try {
    await drain();
    const row = h.row(); row.focus();
    h.push(); await drain();
    assert.equal(h.row(), row);
    assert.equal(document.activeElement, row);
  } finally { await h.close(); }
});

test('pagehide fences late completions and a fresh mount uses only fresh binding', async () => {
  const slots = [], oldProgress = deferred(slots), oldReport = deferred(slots);
  const h = await harness({ progress: () => oldProgress.promise, reports: () => oldReport.promise }, { ignoreAbort: true });
  h.slots.push(...slots);
  try {
    await drain();
    const row = h.row();
    assert.equal(row.dataset.coordinatorId, 'synthetic-lead-A');
    window.dispatchEvent(new Event('pagehide'));
    oldProgress.finish(success(progress())); oldReport.finish(success(report(P, 'synthetic-lead-A', 1, true)));
    await drain();
    assert.equal(h.row(), row, 'late work must not repaint a destroyed surface');
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    row.click(); assert.deepEqual(h.navigated, []);
  } finally { await h.close(); }
  const fresh = await harness({ binding: () => success(binding(P, 'synthetic-fresh-owner', 3)),
    progress: () => success(progress(P, 'synthetic-fresh-owner', 3)),
    reports: () => success(report(P, 'synthetic-fresh-owner', 3)) });
  try {
    await drain();
    assert.equal(fresh.row().dataset.coordinatorId, 'synthetic-fresh-owner');
    assert.ok(!fresh.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    fresh.row().click(); assert.deepEqual(fresh.navigated, ['synthetic-fresh-owner']);
  } finally { await fresh.close(); }
});

// The preceding preserved assertion assumes destroy retains the old node, but
// the real destroy() intentionally empties its host.  This separate test
// verifies the intended empty-host lifecycle without deleting that failure.
test('pagehide clears host; late completions cannot repopulate it; fresh mount starts fresh', async () => {
  const slots = [], oldProgress = deferred(slots), oldReport = deferred(slots);
  const h = await harness({ progress: () => oldProgress.promise, reports: () => oldReport.promise }, { ignoreAbort: true });
  h.slots.push(...slots);
  try {
    await drain();
    const row = h.row(); assert.equal(row.dataset.coordinatorId, 'synthetic-lead-A');
    window.dispatchEvent(new Event('pagehide'));
    assert.equal(h.host().innerHTML, '');
    oldProgress.finish(success(progress())); oldReport.finish(success(report(P, 'synthetic-lead-A', 1, true)));
    await drain();
    assert.equal(h.host().innerHTML, '');
    row.click(); assert.deepEqual(h.navigated, []);
  } finally { await h.close(); }
  const fresh = await harness({ binding: () => success(binding(P, 'synthetic-fresh-owner', 3)),
    progress: () => success(progress(P, 'synthetic-fresh-owner', 3)),
    reports: () => success(report(P, 'synthetic-fresh-owner', 3)) });
  try {
    await drain();
    assert.equal(fresh.row().dataset.coordinatorId, 'synthetic-fresh-owner');
    assert.ok(!fresh.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    fresh.row().click(); assert.deepEqual(fresh.navigated, ['synthetic-fresh-owner']);
  } finally { await fresh.close(); }
});

test('reconnect fences a hung same-project generation and late old HTTP responses', async () => {
  let generation = 0;
  const slots = [], oldBinding = deferred(slots), oldProgress = deferred(slots), oldReport = deferred(slots);
  const h = await harness({
    binding: () => generation === 0 ? oldBinding.promise : success(binding(P, 'synthetic-after-reconnect', 2)),
    progress: () => generation === 0 ? oldProgress.promise : success(progress(P, 'synthetic-after-reconnect', 2)),
    reports: () => generation === 0 ? oldReport.promise : success(report(P, 'synthetic-after-reconnect', 2)),
  }, { ignoreAbort: true });
  h.slots.push(...slots);
  try {
    await drain();
    generation = 1; h.reconnect();
    await drain();
    assert.equal(h.row().dataset.coordinatorId, 'synthetic-after-reconnect');
    const current = h.row();
    oldBinding.finish(success(binding())); oldProgress.finish(success(progress())); oldReport.finish(success(report(P, 'synthetic-lead-A', 1, true)));
    await drain();
    assert.equal(h.row(), current);
    assert.ok(!h.host().textContent.includes('SYNTHETIC-REPORT-SECRET'));
    h.row().click(); assert.deepEqual(h.navigated, ['synthetic-after-reconnect']);
  } finally { await h.close(); }
});

(async () => {
  let failed = 0;
  for (const [name, fn] of tests) {
    try { await fn(); console.log(`PASS ${name}`); }
    catch (error) { failed++; console.log(`FAIL ${name}\n${error.stack || error}`); }
  }
  console.log(`RESULT revision=${which} total=${tests.length} pass=${tests.length - failed} fail=${failed}`);
  process.exitCode = failed ? 1 : 0;
})().catch(error => { console.error(error); process.exitCode = 2; });
