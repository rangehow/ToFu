#!/usr/bin/env node
'use strict';
/* Offline audit: every product module comes from the exact Git object, never
 * the checkout. Only dependencies esbuild and jsdom are loaded from Node's
 * installed packages. No product source is written. Run as described in README. */
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const path = require('node:path').posix;
const { build } = require('esbuild');
const { JSDOM } = require('jsdom');

const REVISIONS = {
  candidate: 'a6ff46ec93155332991e34e5b3e4d06c5345900e',
  legacy: 'b60c9dbdebfa7ad174dd14752caec10a8103411d',
};
const which = process.argv[2];
if (!Object.hasOwn(REVISIONS, which)) throw new Error('Specify candidate or legacy');
const revision = REVISIONS[which];
const git = (...args) => execFileSync('git', ['--no-optional-locks', ...args], {
  encoding: 'utf8', maxBuffer: 64 * 1024 * 1024,
  env: { ...process.env, GIT_NO_LAZY_FETCH: '1', GIT_TERMINAL_PROMPT: '0', GIT_OPTIONAL_LOCKS: '0' },
});

function setDOM() {
  const dom = new JSDOM('<!doctype html><html><body><div id="convList"></div><div id="presenceStrip"></div></body></html>', {
    url: 'https://synthetic.invalid/', // jsdom does not load resources unless explicitly configured to do so
  });
  for (const name of ['window', 'document', 'localStorage', 'navigator', 'HTMLElement', 'Element', 'Node', 'Event', 'CustomEvent', 'MouseEvent', 'KeyboardEvent', 'SVGElement']) {
    Object.defineProperty(globalThis, name, { value: dom.window[name], writable: true, configurable: true });
  }
  return dom;
}

async function loadProduct() {
  assert.equal(git('rev-parse', `${revision}^{commit}`).trim(), revision);
  const tree = git('rev-parse', `${revision}^{tree}`).trim();
  const entries = new Map();
  for (const row of git('ls-tree', '-r', '-z', revision, '--', 'frontend/src').split('\0')) {
    if (!row) continue;
    const match = /^(\d+) (\w+) ([0-9a-f]{40})\t(.+)$/.exec(row);
    assert.ok(match, `invalid tree row ${row}`);
    if (match[2] === 'blob') entries.set(match[4], match[3]);
  }
  const loaded = new Map();
  function resolveSource(request, importer) {
    const root = request.startsWith('/') ? request.slice(1) : path.normalize(path.join(path.dirname(importer), request));
    if (!root.startsWith('frontend/src/')) throw new Error(`Denied source outside frontend/src: ${root}`);
    for (const candidate of [root, `${root}.ts`, `${root}.tsx`, `${root}.js`, `${root}.json`, `${root}/index.ts`, `${root}/index.js`]) {
      if (entries.has(candidate)) return candidate;
    }
    throw new Error(`Git tree missing import ${request} from ${importer}`);
  }
  const entry = `export { createSameTaskReadJoin } from '/frontend/src/features/project-coordination-read-join.ts';
    export { createProjectCoordinationSurface } from '/frontend/src/features/project-coordination-surface.ts';
    export { createProjectEndpoints } from '/frontend/src/api/endpoint-registry/project.ts';
    export { createEndpointPorts } from '/frontend/src/api/endpoint-registry/ports.ts';
    export { apiTransport } from '/frontend/src/api/transport.ts';`;
  const output = await build({
    stdin: { contents: entry, resolveDir: '/', sourcefile: 'audit-entry.ts', loader: 'ts' },
    bundle: true, platform: 'node', format: 'cjs', target: 'node22', write: false, logLevel: 'silent',
    plugins: [{ name: 'fixed-git-tree', setup(b) {
      b.onResolve({ filter: /.*/ }, args => {
        if (!args.path.startsWith('.') && !args.path.startsWith('/')) throw new Error(`External import refused: ${args.path} from ${args.importer}`);
        const isUrl = args.path.endsWith('?url');
        const name = resolveSource(isUrl ? args.path.slice(0, -4) : args.path, args.importer || 'frontend/src/__audit__.ts');
        return { path: name, namespace: isUrl ? 'git-url' : 'git-object' };
      });
      b.onLoad({ filter: /.*/, namespace: 'git-url' }, args => {
        // Vite's ?url is an address, not catalog data. The audit never calls
        // i18n.ready(); unexpected locale fetches are rejected by fakeHTTP.
        loaded.set(args.path, entries.get(args.path));
        return { contents: `export default ${JSON.stringify('/__disabled_audit_locale__/' + path.basename(args.path))}`, loader: 'js' };
      });
      b.onLoad({ filter: /.*/, namespace: 'git-object' }, args => {
        const oid = entries.get(args.path);
        const bytes = git('cat-file', 'blob', oid);
        loaded.set(args.path, oid);
        if (args.path.endsWith('.css')) return { contents: '', loader: 'js' };
        const ext = path.extname(args.path).slice(1);
        return { contents: bytes, loader: ['ts', 'tsx', 'js', 'json'].includes(ext) ? ext : 'text' };
      });
    } }],
  });
  console.log('SOURCE', JSON.stringify({ revision, tree, modules: Object.fromEntries([...loaded].sort(([a], [b]) => a.localeCompare(b))) }));
  const module = { exports: {} };
  new Function('module', 'exports', 'require', output.outputFiles[0].text)(module, module.exports, require);
  const presencePath = 'frontend/src/runtime/sections/presence.js';
  const presenceBlob = entries.get(presencePath);
  const presence = git('cat-file', 'blob', presenceBlob);
  console.log('ADAPTER', JSON.stringify({ path: presencePath, blob: presenceBlob }));
  const pushPath = 'frontend/src/runtime/sections/push.js';
  const pushBlob = entries.get(pushPath);
  const push = git('cat-file', 'blob', pushBlob);
  console.log('PUSH', JSON.stringify({ path: pushPath, blob: pushBlob }));
  return { ...module.exports, presence, push };
}

function fakeHTTP({ ignoreAbort = false } = {}) {
  const calls = [];
  globalThis.fetch = (url, options = {}) => {
    const signal = options.signal;
    const record = { url: String(url), method: options.method || 'GET', signal, abortEvents: 0, responseStatus: null, settled: false };
    calls.push(record);
    return new Promise((resolve, reject) => {
      const abort = () => {
        record.abortEvents++;
        if (!ignoreAbort && !record.settled) { record.settled = true; reject(signal.reason); }
      };
      if (signal?.aborted) abort(); else signal?.addEventListener('abort', abort, { once: true });
      record.respond = (status, data) => {
        if (record.settled) return false;
        record.settled = true; record.responseStatus = status;
        signal?.removeEventListener('abort', abort);
        resolve(new Response(JSON.stringify(status < 400 ? { meta: {}, data } : { error: { kind: status === 401 ? 'unauthorized' : 'forbidden', message: 'synthetic access denied' } }),
          { status, headers: { 'content-type': 'application/json', 'X-Request-ID': `synthetic-${status}` } }));
        return true;
      };
    });
  };
  return { calls };
}
const endpoint = call => new URL(call.url, 'https://synthetic.invalid').pathname;
const fixture = {
  binding: { projectPath: '/synthetic-project', conversationId: 'synthetic-leader', revision: 4, availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } },
  progress: { projectPath: '/synthetic-project', conversationId: 'synthetic-leader', bindingRevision: 4, board: { revision: 1, updatedAt: 1, summary: 'synthetic work', tasks: [{ title: 'synthetic task', status: 'in_progress' }] } },
  reports: { projectPath: '/synthetic-project', conversationId: 'synthetic-leader', bindingRevision: 4, unread: false, latest: null },
};
function respondNormal(call, binding = fixture.binding) {
  const part = endpoint(call);
  if (part.endsWith('/progress')) return call.respond(200, fixture.progress);
  if (part.endsWith('/reports')) return call.respond(200, fixture.reports);
  if (part.endsWith('/coordination')) return call.respond(200, binding);
  if (part.endsWith('/router/worker-model')) return call.respond(200, { workerModel: null });
  if (part.endsWith('/coordination/deliverables')) return call.respond(200, { conversationId: 'synthetic-leader', items: [], tasks: [], otherCount: 0, nextCursor: null });
  throw new Error(`Unexpected HTTP ${part}`);
}
function trackedSignal() {
  const controller = new AbortController();
  const signal = controller.signal;
  const add = signal.addEventListener.bind(signal), remove = signal.removeEventListener.bind(signal);
  const listeners = new Map();
  signal.addEventListener = (type, fn, options) => {
    if (type !== 'abort') return add(type, fn, options);
    const wrapped = (...args) => { if (options?.once) listeners.delete(fn); return fn(...args); };
    listeners.set(fn, wrapped); return add(type, wrapped, options);
  };
  signal.removeEventListener = (type, fn, options) => {
    if (type !== 'abort') return remove(type, fn, options);
    const wrapped = listeners.get(fn); listeners.delete(fn);
    return remove(type, wrapped || fn, options);
  };
  return { controller, signal, count: () => listeners.size };
}
const tick = () => new Promise(resolve => setImmediate(resolve));
async function flush() { for (let i = 0; i < 8; i++) await tick(); }
function api(product) { return product.createProjectEndpoints(product.createEndpointPorts(product.apiTransport, () => 'en')); }
function joined(product, client) {
  const join = product.createSameTaskReadJoin();
  return (p, s) => join(['coordination', p], s, shared => client.coordination(p, shared));
}
function obs(name, value) { console.log('OBS', name, JSON.stringify(value)); }
function counts(calls) { return calls.map(c => ({ path: endpoint(c), status: c.responseStatus, aborted: !!c.signal?.aborted, abortEvents: c.abortEvents })); }

async function answerAll(h) {
  for (let i = 0; i < 8; i++) {
    h.calls.filter(call => !call.settled).forEach(call => respondNormal(call));
    await flush();
    if (h.calls.every(call => call.settled)) return;
  }
  throw new Error('Fixture did not settle after eight answer rounds');
}

function scriptedPush(product) {
  const sockets = [];
  class Socket {
    static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3;
    constructor(url) { this.url = url; this.readyState = Socket.CONNECTING; sockets.push(this); }
    send() {} // in-memory control frames; never a real socket
    close() { this.readyState = Socket.CLOSED; }
  }
  const bridge = new Function('runtimeScope', 'WebSocket', 'apiUrl', product.push +
    '\nreturn {pushSubscribe,pushUnsubscribe,pushOnReconnect,pushConnect};')({}, Socket, value => value);
  const current = () => sockets.at(-1);
  const open = () => { const socket = current(); socket.readyState = Socket.OPEN; socket.onopen(); };
  const close = () => {
    const socket = current(); if (!socket || socket.readyState === Socket.CLOSED) return;
    socket.readyState = Socket.CLOSED; socket.onclose({ code: 1000 });
  };
  return { ...bridge, sockets, open, reconnect() { close(); bridge.pushConnect(); open(); }, close };
}

function mount(product, client, activeId = 'synthetic-ordinary', push = null) {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const runtime = {}, surfaces = [], subscriptions = new Set(), reconnects = new Set(), navigations = [];
  const project = '/synthetic-project';
  const routerStubs = `const createGlobalRouterEntry = () => ({ refresh(){}, destroy(){}, home(){return ''}, conversationId(){return ''} });\n`
    + `const createRouterWatchdogEntry = () => ({ refresh(){}, destroy(){}, location(){return ''}, conversationId(){return ''} });\n`
    + `const conversations = []; const renderConversationList = () => {}; const mergeConversationCatalogRows = () => 0;\n`;
  const createSurface = ports => { const surface = product.createProjectCoordinationSurface(ports); surfaces.push(surface); return surface; };
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'pushOnReconnect', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups',
    routerStubs + product.presence)(runtime,
    (channel, id, callback) => { subscriptions.add(callback); push?.pushSubscribe(channel, id, callback); },
    (channel, id, callback) => { subscriptions.delete(callback); push?.pushUnsubscribe(channel, id, callback); },
    callback => { reconnects.add(callback); const release = push?.pushOnReconnect(callback); return () => { reconnects.delete(callback); release?.(); }; },
    createSurface, product.createSameTaskReadJoin,
    async () => {}, () => ({ id: activeId, projectPath: project }), { project: client },
    () => [{ id: 'synthetic-folder', projectPaths: [project] }], () => 'synthetic-folder', id => navigations.push(id), {},
    () => ({ refresh() {}, destroy() {} }));
  return {
    surfaces, subscriptions, reconnects, navigations, runtime,
    push: () => [...subscriptions].forEach(callback => callback({})),
    reconnect: () => [...reconnects].forEach(callback => callback()),
    destroy: () => window.dispatchEvent(new Event('pagehide')),
    row: () => document.querySelector('#projectCoordinatorEntry .coordination-leader'),
    warning: () => document.querySelector('#projectCoordinatorEntry .coordination-read-error'),
  };
}

async function main() {
  const dom = setDOM();
  // Never allow Node's real network fetch, even during module initialization.
  globalThis.fetch = () => { throw new Error('Unexpected fetch outside fake HTTP case'); };
  const product = await loadProduct();
  const client = api(product);
  let passed = 0, failed = 0;
  async function run(name, fn) {
    try { await fn(); passed++; console.log('PASS', name); }
    catch (error) { failed++; console.log('FAIL', name); console.log(error?.stack || String(error)); }
  }
  const project = '/synthetic-project';

  await run('pre-aborted first caller starts zero HTTP requests', async () => {
    const h = fakeHTTP(); const call = joined(product, client); const dead = trackedSignal();
    const reason = new Error('synthetic-before-start'); dead.controller.abort(reason);
    const result = await Promise.allSettled([call(project, dead.signal)]); await flush();
    obs('preabort-first', { status: result[0].status, sameReason: result[0].reason === reason, requests: counts(h.calls), listeners: dead.count() });
    assert.equal(result[0].status, 'rejected'); assert.equal(result[0].reason, reason); assert.equal(h.calls.length, 0);
  });

  await run('pre-aborted first then live caller in same task issues one HTTP', async () => {
    const h = fakeHTTP(), call = joined(product, client), dead = trackedSignal(), live = trackedSignal();
    dead.controller.abort(new Error('synthetic-before-live'));
    const results = Promise.allSettled([call(project, dead.signal), call(project, live.signal)]);
    const before = counts(h.calls); h.calls.at(-1).respond(200, fixture.binding);
    const settled = await results; await flush();
    obs('preabort-then-live', { before, final: counts(h.calls), results: settled.map(x => x.status), listeners: [dead.count(), live.count()] });
    assert.equal(before.length, 1); assert.deepEqual(settled.map(x => x.status), ['rejected', 'fulfilled']);
    assert.equal(settled[1].value.conversationId, 'synthetic-leader'); assert.deepEqual([dead.count(), live.count()], [0, 0]);
  });

  await run('pre-aborted second caller cannot cancel a live shared request', async () => {
    const h = fakeHTTP(); const call = joined(product, client); const live = trackedSignal(), dead = trackedSignal();
    dead.controller.abort(new Error('synthetic-already-gone'));
    const one = call(project, live.signal), two = call(project, dead.signal);
    const rejected = await Promise.allSettled([two]);
    const before = { count: h.calls.length, aborted: h.calls[0]?.signal.aborted, listeners: [live.count(), dead.count()] };
    h.calls[0].respond(200, fixture.binding); const success = await one; await flush();
    obs('preabort-second', { before, rejected: rejected[0].status, live: success.conversationId, afterListeners: [live.count(), dead.count()], requests: counts(h.calls) });
    assert.equal(before.count, 1); assert.equal(before.aborted, false); assert.equal(rejected[0].status, 'rejected');
    assert.equal(success.conversationId, 'synthetic-leader'); assert.equal(live.count(), 0); assert.equal(dead.count(), 0);
  });

  for (const cancelled of [0, 1]) await run(`two live consumers: cancel ${cancelled === 0 ? 'first' : 'second'} only`, async () => {
    const h = fakeHTTP(), call = joined(product, client), signals = [trackedSignal(), trackedSignal()];
    const pending = signals.map(s => call(project, s.signal));
    const outcomes = Promise.allSettled(pending); signals[cancelled].controller.abort(new Error('synthetic-one-left'));
    const before = { requests: h.calls.length, transportAborted: h.calls[0].signal.aborted, listeners: signals.map(s => s.count()) };
    h.calls[0].respond(200, fixture.binding); const results = await outcomes; await flush();
    obs(`cancel-${cancelled}`, { before, results: results.map(r => r.status), listeners: signals.map(s => s.count()), requests: counts(h.calls) });
    assert.equal(before.requests, 1); assert.equal(before.transportAborted, false);
    assert.equal(results[cancelled].status, 'rejected'); assert.equal(results[1 - cancelled].status, 'fulfilled');
    assert.equal(results[1 - cancelled].value.conversationId, 'synthetic-leader'); assert.deepEqual(signals.map(s => s.count()), [0, 0]);
  });

  await run('last departing consumer aborts transport and permits same-task replacement', async () => {
    const h = fakeHTTP(), call = joined(product, client), a = trackedSignal(), b = trackedSignal(), c = trackedSignal();
    const old = Promise.allSettled([call(project, a.signal), call(project, b.signal)]);
    a.controller.abort(new Error('synthetic-first')); const afterFirst = h.calls[0].signal.aborted;
    b.controller.abort(new Error('synthetic-last')); const afterLast = h.calls[0].signal.aborted;
    const replacement = call(project, c.signal); const immediate = counts(h.calls);
    h.calls[1].respond(200, fixture.binding); const [r, value] = await Promise.all([old, replacement]); await flush();
    obs('last-leaves', { afterFirst, afterLast, immediate, old: r.map(x => x.status), replacement: value.conversationId, listeners: [a.count(), b.count(), c.count()] });
    assert.equal(afterFirst, false); assert.equal(afterLast, true); assert.equal(immediate.length, 2);
    assert.deepEqual(r.map(x => x.status), ['rejected', 'rejected']); assert.equal(value.conversationId, 'synthetic-leader');
    assert.deepEqual([a.count(), b.count(), c.count()], [0, 0, 0]);
  });

  await run('one microtask retires join even while HTTP remains pending', async () => {
    const h = fakeHTTP(), call = joined(product, client), a = trackedSignal(), b = trackedSignal();
    const first = call(project, a.signal); await Promise.resolve(); const second = call(project, b.signal);
    const immediate = counts(h.calls); h.calls[1].respond(200, { ...fixture.binding, revision: 5 });
    h.calls[0].respond(200, fixture.binding); const values = await Promise.all([first, second]); await flush();
    obs('microtask-boundary', { requests: immediate, revisions: values.map(x => x.revision), listeners: [a.count(), b.count()] });
    assert.equal(immediate.length, 2); assert.deepEqual(values.map(x => x.revision), [4, 5]);
    assert.deepEqual([a.count(), b.count()], [0, 0]);
  });

  await run('identity includes endpoint and project path', async () => {
    const h = fakeHTTP(), join = product.createSameTaskReadJoin();
    const a = new AbortController(), b = new AbortController(), c = new AbortController(), d = new AbortController();
    const bind = (p, signal) => join(['coordination', p], signal, shared => client.coordination(p, shared));
    const report = (p, signal) => join(['coordinatorReports', p], signal, shared => client.coordinatorReports(p, shared));
    const values = Promise.all([bind(project, a.signal), bind(project, b.signal), bind('/synthetic-other', c.signal), report(project, d.signal)]);
    const before = counts(h.calls); h.calls.forEach(call => respondNormal(call)); await values; await flush();
    obs('identity', { before, final: counts(h.calls) });
    assert.equal(before.length, 3);
    assert.equal(h.calls.filter(call => endpoint(call).endsWith('/coordination')).length, 2);
    assert.equal(h.calls.filter(call => endpoint(call).endsWith('/reports')).length, 1);
    assert.notEqual(new URL(h.calls[0].url, 'https://synthetic.invalid').search, new URL(h.calls[1].url, 'https://synthetic.invalid').search);
  });

  for (const status of [401, 403]) await run(`HTTP ${status} fans out with status and cleans listeners`, async () => {
    const h = fakeHTTP(), call = joined(product, client), a = trackedSignal(), b = trackedSignal();
    const pending = Promise.allSettled([call(project, a.signal), call(project, b.signal)]);
    h.calls[0].respond(status, null); const results = await pending; await flush();
    const beforeAbort = h.calls[0].signal.aborted; a.controller.abort(); b.controller.abort();
    obs(`http-${status}`, { requests: counts(h.calls), results: results.map(r => ({ status: r.status, code: r.reason?.code, httpStatus: r.reason?.status })), sameError: results[0].reason === results[1].reason, listeners: [a.count(), b.count()], beforeAbort });
    assert.equal(h.calls.length, 1); assert.deepEqual(results.map(r => r.status), ['rejected', 'rejected']);
    assert.deepEqual(results.map(r => r.reason.status), [status, status]); assert.equal(results[0].reason, results[1].reason);
    assert.deepEqual([a.count(), b.count()], [0, 0]); assert.equal(h.calls[0].signal.aborted, false);
  });

  await run('real adapter and surfaces: one HTTP per endpoint and one surface can leave', async () => {
    const h = fakeHTTP(), mounted = mount(product, client);
    try {
      const initial = counts(h.calls); mounted.surfaces[0].destroy(); const afterLeave = counts(h.calls);
      h.calls.forEach(c => respondNormal(c)); await flush();
      const row = mounted.row(); row?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      obs('dom-one-leaves', { initial, afterLeave, final: counts(h.calls), row: row && { id: row.dataset.coordinatorId, role: row.getAttribute('role'), busy: row.getAttribute('aria-busy') }, navigations: mounted.navigations });
      assert.equal(mounted.surfaces.length, 2); assert.equal(initial.length, 3);
      assert.deepEqual(initial.map(x => x.path).sort(), ['/api/v4/project/coordination', '/api/v4/project/coordination/progress', '/api/v4/project/coordination/reports'].sort());
      assert.ok(afterLeave.every(x => !x.aborted)); assert.equal(row?.dataset.coordinatorId, 'synthetic-leader');
      assert.equal(row?.getAttribute('role'), 'button'); assert.deepEqual(mounted.navigations, ['synthetic-leader']);
    } finally { mounted.destroy(); await flush(); }
    assert.equal(mounted.subscriptions.size, 0); assert.equal(mounted.reconnects.size, 0);
  });

  for (const status of [401, 403]) await run(`real adapter: HTTP ${status} removes stale navigation authority`, async () => {
    const h = fakeHTTP(), mounted = mount(product, client);
    try {
      h.calls.forEach(c => respondNormal(c)); await flush();
      const before = mounted.row(); assert.equal(before?.dataset.coordinatorId, 'synthetic-leader');
      mounted.push(); const secondBatch = h.calls.slice(3);
      secondBatch.forEach(c => endpoint(c).endsWith('/coordination') ? c.respond(status, null) : respondNormal(c));
      await flush(); const row = mounted.row(); row?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      obs(`dom-http-${status}`, { requests: counts(h.calls), row: row && { id: row.dataset.coordinatorId, role: row.getAttribute('role'), busy: row.getAttribute('aria-busy'), text: row.textContent }, warning: mounted.warning()?.textContent, navigations: mounted.navigations });
      assert.equal(secondBatch.length, 3); assert.equal(secondBatch.find(c => endpoint(c).endsWith('/coordination')).responseStatus, status);
      assert.notEqual(row?.dataset.coordinatorId, 'synthetic-leader'); assert.notEqual(row?.getAttribute('role'), 'button');
      assert.ok(mounted.warning()); assert.deepEqual(mounted.navigations, []);
    } finally { mounted.destroy(); await flush(); }
  });

  for (const status of [401, 403]) await run(`real coordinator canvas: HTTP ${status} removes previously rendered board`, async () => {
    const h = fakeHTTP(), mounted = mount(product, client, 'synthetic-leader');
    try {
      await answerAll(h);
      const beforeBoard = !!document.querySelector('#presenceStrip .coordinator-progress');
      const initial = h.calls.length;
      mounted.push();
      const second = h.calls.slice(initial);
      second.forEach(c => endpoint(c).endsWith('/coordination') ? c.respond(status, null) : respondNormal(c));
      await answerAll(h);
      const afterBoard = !!document.querySelector('#presenceStrip .coordinator-progress');
      const canvasWarning = document.querySelector('#presenceStrip .coordination-read-error')?.textContent;
      obs(`canvas-http-${status}`, { beforeBoard, afterBoard, canvasWarning, requests: counts(h.calls) });
      assert.equal(beforeBoard, true); assert.equal(second.filter(c => endpoint(c).endsWith('/coordination'))[0]?.responseStatus, status);
      assert.equal(afterBoard, false); assert.ok(canvasWarning);
    } finally { mounted.destroy(); await flush(); }
  });

  await run('same-task reconnect does not rejoin the old transport', async () => {
    const h = fakeHTTP(), mounted = mount(product, client);
    try {
      // Deliberately no await: both subscriptions receive reconnect before the
      // owner schedules its microtask eviction. This tests an edge ordering,
      // not a claim that real WebSocket delivery always has this ordering.
      mounted.reconnect(); const immediate = counts(h.calls);
      // The original pre-reconnect response answers. If a replacement joined
      // that old flight, it can publish this stale identity after reconnect.
      h.calls.slice(0, 3).forEach(c => respondNormal(c)); await flush();
      const displayed = mounted.row()?.dataset.coordinatorId;
      obs('dom-reconnect-same-task', { immediate, displayed, afterOld: counts(h.calls) });
      assert.equal(immediate.length, 6);
      assert.ok(immediate.slice(0, 3).every(c => c.aborted));
    } finally { mounted.destroy(); await flush(); }
  });

  await run('duplicate reconnects while recovering do not schedule another read', async () => {
    const h = fakeHTTP(), mounted = mount(product, client);
    try {
      await flush(); mounted.reconnect();
      // Distinct event-loop tasks: the first recovery HTTP remains unresolved
      // when the next socket reconnect is delivered.
      await tick(); mounted.reconnect();
      const beforeResponse = counts(h.calls);
      h.calls.slice(3).forEach(c => respondNormal(c)); await flush();
      const afterResponse = counts(h.calls);
      obs('dom-duplicate-reconnect', { beforeResponse, afterResponse });
      assert.equal(beforeResponse.length, 6); assert.equal(afterResponse.length, 6);
    } finally { mounted.destroy(); await flush(); }
  });

  // Supplemental, not a replacement for the original failing assertions above:
  // a later reconnect may demand one trailing revalidation. Give that trailing
  // read a changed identity and test both correctness AND whether the two real
  // surfaces coalesce it into one request per endpoint.
  await run('later reconnect is revalidated with at most one shared trailing batch', async () => {
    const h = fakeHTTP(), mounted = mount(product, client);
    try {
      await flush(); mounted.reconnect(); await tick(); mounted.reconnect();
      const beforeRecovery = counts(h.calls);
      h.calls.slice(3).forEach(c => respondNormal(c)); await flush();
      const trailing = h.calls.slice(6);
      const afterSecond = { ...fixture.binding, conversationId: 'after-second-reconnect', revision: 5 };
      for (const c of trailing) {
        const name = endpoint(c);
        if (name.endsWith('/progress')) c.respond(200, { ...fixture.progress, conversationId: afterSecond.conversationId, bindingRevision: 5 });
        else if (name.endsWith('/reports')) c.respond(200, { ...fixture.reports, conversationId: afterSecond.conversationId, bindingRevision: 5 });
        else if (name.endsWith('/coordination')) c.respond(200, afterSecond);
        else throw new Error(`Unexpected trailing HTTP ${name}`);
      }
      await flush();
      const displayed = mounted.row()?.dataset.coordinatorId;
      obs('dom-reconnect-trailing', { beforeRecovery, trailing: counts(trailing), displayed, all: counts(h.calls) });
      // Do not improve request count by suppressing the later reconnect's facts.
      assert.equal(displayed, 'after-second-reconnect');
      assert.equal(beforeRecovery.length, 6);
      assert.equal(trailing.length, 3);
    } finally { mounted.destroy(); await flush(); }
  });

  await run('real push owner: two socket reopen tasks while recovery is pending share that recovery', async () => {
    const h = fakeHTTP(), push = scriptedPush(product), mounted = mount(product, client, 'synthetic-ordinary', push);
    try {
      push.open(); await flush(); push.reconnect(); await tick(); push.reconnect();
      const beforeResponse = counts(h.calls); h.calls.slice(3).forEach(c => respondNormal(c)); await flush();
      const afterResponse = counts(h.calls);
      obs('real-push-duplicate-reconnect', { socketCount: push.sockets.length, beforeResponse, afterResponse });
      assert.equal(push.sockets.length, 3); assert.equal(beforeResponse.length, 6); assert.equal(afterResponse.length, 6);
    } finally { mounted.destroy(); push.close(); await flush(); }
  });

  await run('reconnect after microtask fences old HTTP and old late result cannot paint', async () => {
    const h = fakeHTTP({ ignoreAbort: true }), mounted = mount(product, client);
    try {
      await flush(); mounted.reconnect(); const beforeResponse = counts(h.calls);
      const newer = h.calls.slice(3); newer.forEach(c => respondNormal(c, { ...fixture.binding, conversationId: 'synthetic-new' }));
      await flush(); const afterNew = mounted.row()?.dataset.coordinatorId;
      h.calls.slice(0, 3).forEach(c => respondNormal(c)); await flush(); const afterOld = mounted.row()?.dataset.coordinatorId;
      obs('dom-reconnect', { beforeResponse, final: counts(h.calls), afterNew, afterOld });
      assert.equal(beforeResponse.length, 6); assert.ok(beforeResponse.slice(0, 3).every(c => c.aborted));
      assert.equal(afterNew, 'synthetic-new'); assert.equal(afterOld, 'synthetic-new');
    } finally { mounted.destroy(); h.calls.forEach(c => { if (!c.settled) respondNormal(c); }); await flush(); }
  });

  await run('pagehide aborts every outstanding underlying request and unsubscribes both surfaces', async () => {
    const h = fakeHTTP(), mounted = mount(product, client);
    const before = counts(h.calls); mounted.destroy(); await flush();
    obs('dom-pagehide', { before, after: counts(h.calls), subscriptions: mounted.subscriptions.size, reconnects: mounted.reconnects.size, row: !!mounted.row() });
    assert.equal(before.length, 3); assert.ok(h.calls.every(c => c.signal.aborted && c.abortEvents === 1));
    assert.equal(mounted.subscriptions.size, 0); assert.equal(mounted.reconnects.size, 0); assert.equal(mounted.row(), null);
  });
  console.log('SUMMARY', JSON.stringify({ revision, passed, failed }));
  dom.window.close(); if (failed) process.exitCode = 1;
}
main().catch(error => { console.error('HARNESS ERROR', error?.stack || error); process.exitCode = 1; });
