#!/usr/bin/env node
/* Offline, opt-in synthetic benchmark. This is not a product test or a browser.
 * Loads both exact Git objects, real retained presence + typed surface + join +
 * API endpoint/transport, and replaces only fetch with a deterministic fixture.
 * See README in the audit report for scope and interpretation. */
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const Module = require('node:module');
const { execFileSync } = require('node:child_process');
// Fixed Git objects must already exist; never allow a lazy network fetch.
process.env.GIT_NO_LAZY_FETCH = '1';
process.env.GIT_TERMINAL_PROMPT = '0';
const { performance } = require('node:perf_hooks');
const { JSDOM } = require('jsdom');
const esbuild = require('esbuild');
const base = 'b60c9dbdebfa7ad174dd14752caec10a8103411d';
const candidate = 'a6ff46ec93155332991e34e5b3e4d06c5345900e';
const sourcePaths = [
  'frontend/src/runtime/sections/presence.js',
  'frontend/src/features/project-coordination-surface.ts',
  'frontend/src/features/project-coordination-read-join.ts',
  'frontend/src/api/endpoint-registry/project.ts',
  'frontend/src/api/endpoint-registry/ports.ts',
  'frontend/src/api/transport.ts',
];
const root = execFileSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' }).trim();
const scratch = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), 'owner-perf-'));
const samples = Number(process.env.AUDIT_SAMPLES || 20);
const warmups = 2;
if (!Number.isInteger(samples) || samples < 1 || samples > 1000) throw new Error('AUDIT_SAMPLES must be 1..1000');
const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' }).trim();
// Calls outside fake fetch are rejected. This is a JS-level guard, NOT a whole-
// process OS network/IPC sandbox. Nothing starts a real browser or server.
for (const name of ['node:net', 'node:http', 'node:https', 'node:dgram', 'node:dns']) {
  const mod = require(name);
  for (const key of ['connect', 'createConnection', 'request', 'get', 'createSocket', 'lookup', 'resolve', 'resolve4', 'resolve6']) {
    if (typeof mod[key] === 'function') mod[key] = () => { throw new Error('audit: external networking forbidden'); };
  }
}
function extract(sha) {
  const dir = path.join(scratch, sha);
  fs.mkdirSync(dir);
  // Both names are fixed hexadecimal constants; tar reads only tracked source.
  const archive = execFileSync('git', ['archive', sha, 'frontend/src'], { cwd: root, maxBuffer: 128 * 1024 * 1024 });
  execFileSync('tar', ['-x', '-C', dir], { input: archive, maxBuffer: 1024 * 1024 });
  return dir;
}
function bundle(dir) {
  return esbuild.buildSync({
    stdin: { resolveDir: dir, sourcefile: 'audit-fixture-entry.ts', contents: `
      export { createProjectCoordinationSurface } from './frontend/src/features/project-coordination-surface';
      export { createSameTaskReadJoin } from './frontend/src/features/project-coordination-read-join';
      export { createCoordinatorConversationGroups } from './frontend/src/features/coordinator-conversation-group';
      export { createProjectConversationNavigation } from './frontend/src/features/project-conversation-navigation';
      export { createProjectEndpoints } from './frontend/src/api/endpoint-registry/project';
      export { createEndpointPorts } from './frontend/src/api/endpoint-registry/ports';
      export { apiTransport } from './frontend/src/api/transport';
    ` },
    bundle: true, platform: 'node', format: 'cjs', target: 'node22', write: false,
    loader: { '.css': 'empty' }, logLevel: 'silent',
  }).outputFiles[0].text;
}
function windowGlobals(dom) {
  const w = dom.window;
  for (const name of ['window', 'document', 'navigator', 'localStorage', 'HTMLElement', 'Element', 'Node', 'SVGElement',
    'HTMLButtonElement', 'HTMLInputElement', 'HTMLTextAreaElement', 'HTMLDetailsElement', 'Event', 'CustomEvent',
    'KeyboardEvent', 'MouseEvent', 'MutationObserver', 'DOMException']) {
    Object.defineProperty(globalThis, name, { value: name === 'window' ? w : w[name], writable: true, configurable: true });
  }
}
function evaluate(bundleText) {
  const m = new Module(path.join(scratch, 'fixture.cjs'), module);
  m.filename = path.join(scratch, 'fixture.cjs');
  m.paths = module.paths;
  m._compile(bundleText, m.filename);
  return m.exports;
}
const binding = { projectPath: '/fixture-project', conversationId: 'fixture-leader', revision: 4,
  availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } };
const progress = { projectPath: '/fixture-project', conversationId: 'fixture-leader', bindingRevision: 4,
  board: { revision: 1, updatedAt: 1, summary: 'fixture board is ready', tasks: [{ title: 'fixture work', status: 'in_progress' }] } };
const report = { projectPath: '/fixture-project', conversationId: 'fixture-leader', bindingRevision: 4, unread: false,
  latest: { turnId: 'fixture-report', ordinal: 1, createdAt: 1, title: 'fixture report is ready', kind: 'delivery', content: 'fixture' } };
const paths = {
  '/api/v4/project/coordination': ['binding', binding],
  '/api/v4/project/coordination/progress': ['progress', progress],
  '/api/v4/project/coordination/reports': ['reports', report],
  '/api/v4/project/coordination/conversations': ['workers', { conversations: [], nextCursor: null, coverage: 'complete' }],
};
const round = x => x == null ? null : Math.round(x * 1000) / 1000;
async function one(version, scenario, iteration, warmup) {
  const dom = new JSDOM('<!doctype html><html><body><div id="convList"></div><div id="presenceStrip"></div></body></html>',
    { url: 'http://fixture.invalid/' });
  windowGlobals(dom);
  const records = [];
  let started = 0;
  globalThis.fetch = window.fetch = (input, init = {}) => {
    const url = new URL(String(input), 'http://fixture.invalid/');
    if (url.origin !== 'http://fixture.invalid' || !paths[url.pathname] || init.method !== 'GET' || url.searchParams.get('path') !== '/fixture-project') {
      throw new Error(`unexpected fake HTTP ${init.method} ${url}`);
    }
    const [name, body] = paths[url.pathname];
    const record = { name, at_ms: round(performance.now() - started), ended_ms: null, aborted: false };
    records.push(record);
    return new Promise((resolve, reject) => {
      const signal = init.signal;
      const onAbort = () => { clearTimeout(timer); record.aborted = true; record.ended_ms = round(performance.now() - started); reject(signal.reason); };
      const timer = setTimeout(() => {
        signal?.removeEventListener('abort', onAbort);
        record.ended_ms = round(performance.now() - started);
        resolve(new Response(JSON.stringify({ data: body, meta: {} }), { status: 200, headers: { 'content-type': 'application/json' } }));
      }, scenario.delays[name] ?? 0);
      if (signal?.aborted) onAbort(); else signal?.addEventListener('abort', onAbort, { once: true });
    });
  };
  const lib = evaluate(version.bundle);
  const api = lib.createProjectEndpoints(lib.createEndpointPorts(lib.apiTransport, () => 'en'));
  const runtime = {};
  const observed = { navigation_ms: null, work_ms: null, final_ms: null };
  let sidebarRefreshSettled = false, sidebarRefreshFailed = false;
  const capture = () => {
    const leader = document.querySelector('#projectCoordinatorEntry .coordination-leader[role="button"][data-coordinator-id="fixture-leader"]');
    const meta = leader?.querySelector('.coordination-leader-meta')?.textContent;
    const now = round(performance.now() - started);
    if (leader && observed.navigation_ms == null) observed.navigation_ms = now;
    // Not 'common.loading', a placeholder, an empty card, or merely an ID.
    if (meta === 'coordinatorProgress.sidebar.active' && observed.work_ms == null) observed.work_ms = now;
    if (sidebarRefreshSettled && !sidebarRefreshFailed && meta === 'coordinatorProgress.sidebar.active'
      && records.some(r => r.name === 'reports' && r.ended_ms !== null && !r.aborted) && observed.final_ms == null) observed.final_ms = now;
  };
  const observer = new MutationObserver(capture);
  observer.observe(document.body, { childList: true, subtree: true, characterData: true, attributes: true });
  const routerStub = `const createGlobalRouterEntry=()=>({refresh(){},destroy(){},home(){return ''},conversationId(){return ''}});\n`
    + `const createRouterWatchdogEntry=()=>({refresh(){},destroy(){},location(){return ''},conversationId(){return ''}});\n`;
  const presence = fs.readFileSync(path.join(version.dir, 'frontend/src/runtime/sections/presence.js'), 'utf8');
  let outcome = 'unknown';
  try {
    const startPresence = new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface',
      'createSameTaskReadJoin', 'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
      'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups',
      `const conversations=[]; ${routerStub} const mergeConversationCatalogRows=()=>0; const renderConversationList=()=>{};\n${presence}`);
    started = performance.now();
    const instrumentSurface = ports => {
      const surface = lib.createProjectCoordinationSurface(ports);
      const refresh = surface.refresh;
      surface.refresh = (...args) => {
        const flight = refresh(...args);
        if (ports.mode === 'sidebar' && !sidebarRefreshSettled) Promise.resolve(flight).then(() => {
          sidebarRefreshSettled = true; capture();
        }, () => { sidebarRefreshFailed = true; sidebarRefreshSettled = true; });
        return flight;
      };
      return surface;
    };
    startPresence(runtime, () => {}, () => {}, instrumentSurface, lib.createSameTaskReadJoin,
      () => Promise.resolve(), () => ({ id: 'fixture-ordinary', projectPath: '/fixture-project' }), { project: api },
      () => [{ id: 'fixture-folder', projectPaths: ['/fixture-project'] }], () => 'fixture-folder', () => {},
      lib.createProjectConversationNavigation(), lib.createCoordinatorConversationGroups);
    await new Promise(resolve => {
      const limit = performance.now() + 2000;
      const tick = () => {
        capture();
        if (observed.final_ms != null || performance.now() > limit) return resolve();
        setTimeout(tick, 1);
      };
      tick();
    });
    capture();
    outcome = observed.final_ms == null ? 'not_completed_within_2000ms' : 'sidebar_refresh_settled_report_received_work_visible';
    const beforeCleanup = records.map(r => ({ ...r }));
    return { version: version.name, sha: version.sha, scenario: scenario.name, iteration, warmup, ...observed,
      completed: observed.final_ms != null, final_state: outcome, http_count: beforeCleanup.length, http: beforeCleanup };
  } finally {
    observer.disconnect();
    window.dispatchEvent(new Event('pagehide'));
    dom.window.close();
  }
}
function stats(values) {
  const v = values.filter(x => x != null).sort((a, b) => a - b);
  return { observed: v.length, p50: v.length ? v[Math.ceil(v.length * .5) - 1] : null,
    p95: v.length ? v[Math.ceil(v.length * .95) - 1] : null, min: v[0] ?? null, max: v.at(-1) ?? null };
}
(async () => {
  const versions = [base, candidate].map((sha, i) => {
    const dir = extract(sha);
    return { sha, name: i ? 'candidate' : 'main', dir, bundle: bundle(dir) };
  });
  const scenarios = [
    { name: 'report_slow', delays: { binding: 3, progress: 7, reports: 80, workers: 1 } },
    { name: 'all_fast', delays: { binding: 3, progress: 7, reports: 25, workers: 1 } },
  ];
  const rows = [];
  // Alternate AB / BA. New jsdom/owner per sample; warmed bundles only.
  for (const scenario of scenarios) for (let i = -warmups; i < samples; i++) {
    for (const v of (i % 2 ? [...versions].reverse() : versions)) rows.push(await one(v, scenario, i, i < 0));
  }
  const summaries = [];
  for (const scenario of scenarios) for (const v of versions) {
    const subset = rows.filter(r => !r.warmup && r.version === v.name && r.scenario === scenario.name);
    summaries.push({ version: v.name, sha: v.sha, scenario: scenario.name, n: subset.length,
      completed: subset.filter(r => r.completed).length, navigation_ms: stats(subset.map(r => r.navigation_ms)),
      work_ms: stats(subset.map(r => r.work_ms)), final_ms: stats(subset.map(r => r.final_ms)),
      http_count: stats(subset.map(r => r.http_count)) });
  }
  const blobs = Object.fromEntries(versions.map(v => [v.name, Object.fromEntries(sourcePaths.map(p => [p, git('rev-parse', `${v.sha}:${p}`)]))]));
  const output = { metric: 'synthetic-jsdom-real-presence-api-transport-fake-fetch', units: 'ms',
    limitations: 'no OS-wide network/IPC sandbox; fake fetch + JS-level guard only; no browser/layout/production/network',
    clock: 'node:perf_hooks monotonic performance.now; T0 immediately before retained presence invocation',
    work_definition: 'real sidebar row meta is coordinatorProgress.sidebar.active, not loading/placeholder',
    final_definition: 'real sidebar refresh promise fulfilled after report response and work meta visible (report is read/no unread override)',
    quantile: 'nearest-rank ceil(p*N), excluding null; observed coverage explicit',
    samples_per_scenario_per_version: samples, warmups_per_scenario_per_version: warmups,
    node: process.version, jsdom: require('jsdom/package.json').version, esbuild: require('esbuild/package.json').version,
    scenarios, blobs, summaries, rows };
  process.stdout.write(JSON.stringify(output, null, 2) + '\n');
  if (rows.some(r => !r.warmup && !r.completed)) process.exitCode = 1;
})().catch(error => { console.error(error.stack || error); process.exitCode = 1; });
