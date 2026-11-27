#!/usr/bin/env node
/* Opt-in counterexample: real management drawer, join, endpoint facade and
 * transport against fake fetch. No real server/browser/user data. */
'use strict';
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const Module = require('node:module');
const { execFileSync } = require('node:child_process');
// Fixed Git objects must already exist; never allow a lazy network fetch.
process.env.GIT_NO_LAZY_FETCH = '1';
process.env.GIT_TERMINAL_PROMPT = '0';
const { performance } = require('node:perf_hooks');
const { JSDOM } = require('jsdom');
const esbuild = require('esbuild');
const candidate = 'a6ff46ec93155332991e34e5b3e4d06c5345900e';
const base = 'b60c9dbdebfa7ad174dd14752caec10a8103411d';
const root = execFileSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' }).trim();
const scratch = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), 'owner-reauth-'));
for (const name of ['node:net', 'node:http', 'node:https', 'node:dgram', 'node:dns']) {
  const mod = require(name);
  for (const key of ['connect', 'createConnection', 'request', 'get', 'createSocket', 'lookup', 'resolve', 'resolve4', 'resolve6']) {
    if (typeof mod[key] === 'function') mod[key] = () => { throw new Error('audit: external networking forbidden'); };
  }
}
function bundle(sha) {
  const dir = path.join(scratch, sha); fs.mkdirSync(dir);
  const archive = execFileSync('git', ['archive', sha, 'frontend/src'], { cwd: root, maxBuffer: 128 * 1024 * 1024 });
  execFileSync('tar', ['-x', '-C', dir], { input: archive });
  return esbuild.buildSync({ stdin: { resolveDir: dir, sourcefile: 'fixture.ts', contents: `
    export { openProjectCoordination } from './frontend/src/features/project-coordination';
    export { createSameTaskReadJoin } from './frontend/src/features/project-coordination-read-join';
    export { createProjectEndpoints } from './frontend/src/api/endpoint-registry/project';
    export { createEndpointPorts } from './frontend/src/api/endpoint-registry/ports';
    export { apiTransport } from './frontend/src/api/transport';
  ` }, bundle: true, platform: 'node', format: 'cjs', target: 'node22', write: false,
  loader: { '.css': 'empty' }, logLevel: 'silent' }).outputFiles[0].text;
}
function setupDom() {
  const dom = new JSDOM('<!doctype html><html><body></body></html>', { url: 'http://fixture.invalid/' });
  const w = dom.window;
  for (const name of ['window', 'document', 'navigator', 'localStorage', 'HTMLElement', 'HTMLDialogElement', 'Element', 'Node',
    'SVGElement', 'HTMLButtonElement', 'HTMLInputElement', 'HTMLTextAreaElement', 'HTMLDetailsElement', 'Event', 'CustomEvent',
    'KeyboardEvent', 'MouseEvent', 'MutationObserver', 'DOMException']) {
    Object.defineProperty(globalThis, name, { value: name === 'window' ? w : w[name], writable: true, configurable: true });
  }
  HTMLDialogElement.prototype.showModal = function() { this.open = true; };
  HTMLDialogElement.prototype.close = function() { this.open = false; this.dispatchEvent(new Event('close')); };
  return dom;
}
function load(code) {
  const m = new Module(path.join(scratch, 'fixture.cjs'), module); m.filename = path.join(scratch, 'fixture.cjs'); m.paths = module.paths;
  m._compile(code, m.filename); return m.exports;
}
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(pred, label) {
  const deadline = performance.now() + 1500;
  while (!pred()) { if (performance.now() > deadline) throw Error(`timeout: ${label}`); await sleep(2); }
}
function protectedByHiddenOrInert(el) {
  for (let n = el; n; n = n.parentElement) if (n.hidden || n.inert === true || n.hasAttribute('inert')) return true;
  return false;
}
function byButton(label) { return [...document.querySelectorAll('button')].find(b => b.textContent === label); }
async function run(sha, code, denyStatus) {
  const dom = setupDom(), calls = [], events = [], navigated = [];
  let phase = 'initial', releaseWork;
  const start = performance.now(), now = () => Math.round((performance.now() - start) * 1000) / 1000;
  const oldBinding = { projectPath: '/fixture-project', conversationId: 'fixture-owner-A', revision: 1, availability: 'available',
    capabilities: { assign: false, sendMessage: false, steerSubagent: false } };
  const freshBinding = { ...oldBinding, conversationId: 'fixture-owner-B', revision: 2 };
  const oldBoard = { active: [{ id: 'old-work', conversationId: 'fixture-worker-A', title: 'fixture old owner work', status: 'active' }], recentOutcomes: [] };
  const newBoard = { active: [{ id: 'new-work', conversationId: 'fixture-worker-B', title: 'fixture new owner work', status: 'active' }], recentOutcomes: [] };
  globalThis.fetch = window.fetch = (input, init = {}) => {
    const u = new URL(String(input), 'http://fixture.invalid/');
    if (u.origin !== 'http://fixture.invalid' || !['/api/v4/project/coordination', '/api/v4/project/board'].includes(u.pathname)
      || init.method !== 'GET' || u.searchParams.get('path') !== '/fixture-project') throw Error(`unexpected fake HTTP ${u}`);
    const r = { phase, path: u.pathname, at_ms: now(), status: null, aborted: false }; calls.push(r);
    const result = (body, status = 200) => { r.status = status; return new Response(JSON.stringify(status === 200 ? { data: body, meta: {} }
      : { error: { code: 'forbidden', message: 'fixture access denied' }, meta: {} }),
      { status, headers: { 'content-type': 'application/json' } }); };
    if (u.pathname.endsWith('/coordination')) return Promise.resolve(phase === 'denied' ? result({}, denyStatus)
      : result(phase === 'initial' ? oldBinding : freshBinding));
    if (phase !== 'recovery') return Promise.resolve(result(oldBoard));
    return new Promise((resolve, reject) => {
      let settled = false;
      releaseWork = () => { if (!settled) { settled = true; resolve(result(newBoard)); } };
      init.signal?.addEventListener('abort', () => {
        if (!settled) { settled = true; r.aborted = true; reject(init.signal.reason); }
      }, { once: true });
    });
  };
  const lib = load(code), api = lib.createProjectEndpoints(lib.createEndpointPorts(lib.apiTransport, () => 'en'));
  const join = lib.createSameTaskReadJoin();
  const read = (name, p, signal) => join([name, p], signal, shared => api[name](p, shared));
  const ports = { path: '/fixture-project', currentConversationId: 'fixture-ordinary', currentPath: () => '/fixture-project',
    currentConversation: () => 'fixture-ordinary', binding: (p, s) => read('coordination', p, s), board: (p, s) => read('board', p, s),
    bind: async () => {}, navigate: id => navigated.push(id), openEvidence() {} };
  const opened = lib.openProjectCoordination(ports);
  try {
    await until(() => document.body.textContent.includes('fixture old owner work'), 'initial old owner work visible');
    const oldNode = [...document.querySelectorAll('.coordination-work-row')].find(n => n.textContent.includes('fixture old owner work'));
    if (!oldNode) throw Error('fixture row absent');
    events.push({ stage: 'initial', at_ms: now(), oldVisible: !protectedByHiddenOrInert(oldNode), oldConnected: oldNode.isConnected });
    phase = 'denied'; byButton('projectCoordination.refresh').click();
    await until(() => document.body.textContent.includes('fixture access denied'), 'denial warning');
    events.push({ stage: 'denied', at_ms: now(), oldVisible: oldNode.isConnected && !protectedByHiddenOrInert(oldNode),
      oldConnected: oldNode.isConnected, retryFocused: document.activeElement === byButton('projectCoordination.retry') });
    phase = 'recovery'; byButton('projectCoordination.retry').click();
    await until(() => releaseWork && calls.some(c => c.phase === 'recovery' && c.path.endsWith('/coordination') && c.status === 200), 'new owner binding returns');
    await sleep(10); // allow the actual promise pipeline to update the DOM while fake work stays pending
    const oldAfter = [...document.querySelectorAll('.coordination-work-row')].find(n => n.textContent.includes('fixture old owner work'));
    const visible = !!oldAfter && !protectedByHiddenOrInert(oldAfter);
    events.push({ stage: 'reauthorized-new-owner-work-pending', at_ms: now(), oldVisible: visible,
      oldConnected: !!oldAfter?.isConnected, oldIdentityRetained: oldAfter === oldNode,
      freshWorkStillPending: calls.some(c => c.phase === 'recovery' && c.path.endsWith('/board') && c.status === null),
      callsAtThisMoment: calls.map(c => ({ ...c })) });
    if (visible) {
      const button = [...oldAfter.querySelectorAll('button')].find(b => b.textContent === 'projectCoordination.openWorker');
      if (button) button.click();
    }
    events.push({ stage: 'old-work-action', at_ms: now(), navigated: [...navigated] });
    releaseWork?.();
    const checks = {
      initial_fixture_visible: events[0].oldVisible === true,
      denial_hides_previous_work: events[1].oldVisible === false,
      denial_focuses_retry: events[1].retryFocused === true,
      reauth_does_not_expose_previous_owner_work: events[2].oldVisible === false,
      reauth_old_owner_action_cannot_navigate: !navigated.includes('fixture-worker-A'),
    };
    return { sha, denyStatus, checks, events, calls, note: 'Structural hidden/inert and synthetic jsdom click only; no browser, accessibility tree, or backend authorization evidence.' };
  } finally {
    document.querySelector('dialog')?.close();
    releaseWork?.();
    await Promise.race([opened, sleep(1000)]);
    dom.window.close();
  }
}
(async () => {
  const codes = [[base, bundle(base)], [candidate, bundle(candidate)]];
  const results = [];
  for (const [sha, code] of codes) for (const status of [401, 403]) {
    try { results.push(await run(sha, code, status)); }
    catch (e) { results.push({ sha, denyStatus: status, harnessError: String(e.stack || e) }); }
  }
  process.stdout.write(JSON.stringify({ test: 'reauthorization-new-owner-stalled-work', results }, null, 2) + '\n');
  if (results.some(r => r.sha === candidate && (r.harnessError || Object.values(r.checks).includes(false)))) process.exitCode = 1;
})().catch(e => { console.error(e.stack || e); process.exitCode = 1; });
