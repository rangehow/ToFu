#!/usr/bin/env node
/* Opt-in integration audit: actual drawer, endpoint facade/transport and join;
 * fake fetch, synthetic DOM and data only. No source changes or network. */
'use strict';
const fs = require('node:fs'), path = require('node:path'), os = require('node:os');
const Module = require('node:module');
const { execFileSync } = require('node:child_process');
const { performance } = require('node:perf_hooks');
const { JSDOM } = require('jsdom'), esbuild = require('esbuild');
process.env.GIT_NO_LAZY_FETCH = '1'; process.env.GIT_TERMINAL_PROMPT = '0';
const root = execFileSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' }).trim();
const temp = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), 'audit-drawer-'));
const commits = { old: 'b60c9dbdebfa7ad174dd14752caec10a8103411d', candidate: 'a6ff46ec93155332991e34e5b3e4d06c5345900e' };
for (const name of ['node:net', 'node:http', 'node:https', 'node:dgram', 'node:dns']) {
  const m = require(name);
  for (const key of ['connect', 'createConnection', 'request', 'get', 'createSocket', 'lookup', 'resolve', 'resolve4', 'resolve6'])
    if (typeof m[key] === 'function') m[key] = () => { throw Error('network forbidden by audit'); };
}
function build(sha) {
  const dir = path.join(temp, sha); fs.mkdirSync(dir);
  const src = execFileSync('git', ['archive', sha, 'frontend/src'], { cwd: root, maxBuffer: 128 * 1024 * 1024 });
  execFileSync('tar', ['-x', '-C', dir], { input: src });
  return esbuild.buildSync({ stdin: { resolveDir: dir, sourcefile: 'entry.ts', contents: `
    export { openProjectCoordination } from './frontend/src/features/project-coordination';
    export { createSameTaskReadJoin } from './frontend/src/features/project-coordination-read-join';
    export { createProjectEndpoints } from './frontend/src/api/endpoint-registry/project';
    export { createEndpointPorts } from './frontend/src/api/endpoint-registry/ports';
    export { apiTransport } from './frontend/src/api/transport';` }, bundle: true, platform: 'node', format: 'cjs',
    target: 'node22', write: false, loader: { '.css': 'empty' }, logLevel: 'silent' }).outputFiles[0].text;
}
function setup(code) {
  const dom = new JSDOM('<!doctype html><html><body></body></html>', { url: 'http://fixture.invalid/' });
  for (const n of ['window','document','navigator','localStorage','HTMLElement','HTMLDialogElement','HTMLFormElement',
    'HTMLInputElement','HTMLSelectElement','HTMLTextAreaElement','HTMLButtonElement','HTMLDetailsElement','Element','Node',
    'SVGElement','Event','CustomEvent','MouseEvent','KeyboardEvent','MutationObserver','DOMException'])
    Object.defineProperty(globalThis, n, { value: n === 'window' ? dom.window : dom.window[n], writable: true, configurable: true });
  HTMLDialogElement.prototype.showModal = function() { this.open = true; };
  HTMLDialogElement.prototype.close = function() { this.open = false; this.dispatchEvent(new Event('close')); };
  const m = new Module(path.join(temp, 'fixture.cjs'), module); m.filename = path.join(temp, 'fixture.cjs'); m.paths = module.paths;
  m._compile(code, m.filename);
  const lib = m.exports, api = lib.createProjectEndpoints(lib.createEndpointPorts(lib.apiTransport, () => 'en'));
  const join = lib.createSameTaskReadJoin();
  return { dom, lib, api, read: (name, args, signal) => join([name, ...args], signal, shared => api[name](...args, shared)) };
}
const sleep = ms => new Promise(r => setTimeout(r, ms));
async function until(pred, label, max = 1500) {
  const end = performance.now() + max; while (!pred()) { if (performance.now() > end) throw Error(`fixture timeout: ${label}`); await sleep(2); }
}
const owner = (id, revision) => ({ projectPath: '/fixture-project', conversationId: id, revision, availability: 'available',
  capabilities: { assign: false, sendMessage: false, steerSubagent: false } });
const oldBoard = { active: [{ id: 'old', title: 'fixture stale work', conversationId: 'old-worker', status: 'active' }], recentOutcomes: [] };
const emptyBoard = { active: [], recentOutcomes: [] };
const emptyAssignments = { assignments: [], olderCursor: null, newerCursor: null };
const button = text => [...document.querySelectorAll('button')].find(b => b.textContent === text);
function protectedNode(el) { for (let n = el; n; n = n.parentElement) if (n.hidden || n.inert === true || n.hasAttribute('inert')) return true; return false; }
function responses(handler) {
  const calls = [];
  globalThis.fetch = window.fetch = (input, init = {}) => {
    const u = new URL(String(input), 'http://fixture.invalid/');
    const allowed = ['/api/v4/project/board', '/api/v4/project/coordination', '/api/v4/project/coordination/assignments'];
    if (u.origin !== 'http://fixture.invalid' || !allowed.includes(u.pathname) || init.method !== 'GET' || u.searchParams.get('path') !== '/fixture-project')
      throw Error(`forbidden fake HTTP ${init.method} ${u}`);
    const c = { path: u.pathname, phase: handler.phase(), status: null, aborted: false }; calls.push(c);
    init.signal?.addEventListener('abort', () => { c.aborted = true; }, { once: true });
    const reply = (status, body) => { c.status = status; return new Response(JSON.stringify(status < 400 ? { data: body, meta: {} }
      : { error: { kind: 'fixture_error', message: `fixture HTTP ${status}` }, meta: {} }),
      { status, headers: { 'content-type': 'application/json' } }); };
    return handler.respond(c, reply);
  };
  return calls;
}
function createPorts(f, currentId, writes = []) {
  return { path: '/fixture-project', currentConversationId: currentId, currentPath: () => '/fixture-project', currentConversation: () => currentId,
    binding: (p,s) => f.read('coordination', [p], s), board: (p,s) => f.read('board', [p], s), bind: async () => {},
    navigate() {}, openEvidence() {}, dispatch: { recipients: () => [], humanTurns: () => [], commandId: () => 'fixture-command',
      list: (p,id,opts,s) => f.read('coordinationAssignments', [p,id,opts], s),
      grant: async body => { writes.push(body); throw Error('fixture write refused'); }, dispatch: async () => { throw Error('unexpected'); },
      revoke: async () => { throw Error('unexpected'); }, review: async () => { throw Error('unexpected'); }, publish: async () => { throw Error('unexpected'); } } };
}
async function bindingEarlyFailure(code, version) {
  const f = setup(code); let phase = 'initial', releaseOld;
  const calls = responses({ phase: () => phase, respond(c, reply) {
    if (c.path.endsWith('/assignments')) return Promise.resolve(reply(200, emptyAssignments));
    if (c.path.endsWith('/coordination')) return Promise.resolve(phase === 'initial' ? reply(500, {}) : reply(200, owner('owner-A', 1)));
    if (phase !== 'initial') return Promise.resolve(reply(200, emptyBoard));
    return new Promise(resolve => { releaseOld = () => resolve(reply(200, oldBoard)); }); // deliberately ignores abort
  } });
  const run = f.lib.openProjectCoordination(createPorts(f, 'owner-A')); let closed = false;
  try {
    await until(() => !!releaseOld && calls.some(c => c.status === 500), 'initial 500 and hanging work');
    await sleep(50); // observation window, not a performance threshold
    const errorBeforeOld = !!button('projectCoordination.retry') && document.body.textContent.includes('fixture HTTP 500');
    const pendingAtError = calls.find(c => c.path.endsWith('/board') && c.phase === 'initial')?.status === null;
    const firstAbort = calls.find(c => c.path.endsWith('/board') && c.phase === 'initial')?.aborted;
    // The old version cannot retry until the held read is released. Record that
    // observed failure before proceeding, then permit a comparable recovery.
    if (!errorBeforeOld) { releaseOld(); await until(() => !!button('projectCoordination.retry'), 'legacy delayed error'); }
    phase = 'recovery'; button('projectCoordination.retry').click();
    await until(() => document.body.textContent.includes('projectCoordination.openCoordinator')
      && calls.some(c => c.phase === 'recovery' && c.path.endsWith('/board') && c.status === 200), 'retry recovery');
    releaseOld(); await sleep(10);
    const staleVisible = document.body.textContent.includes('fixture stale work');
    return { case: 'binding-500-vs-hung-work', version, errorBeforeOld, pendingAtError, firstAbort,
      staleVisibleAfterRecovery: staleVisible, checks: { error_before_old_work_settles: errorBeforeOld, old_work_does_not_repaint: !staleVisible }, calls };
  } finally { releaseOld?.(); document.querySelector('dialog')?.close(); closed = await Promise.race([run.then(() => true), sleep(500).then(() => false)]); f.dom.window.close(); }
}
async function draftIsolation(code, version, denyStatus) {
  const f = setup(code), writes = []; let phase = 'initial';
  const calls = responses({ phase: () => phase, respond(c, reply) {
    if (c.path.endsWith('/assignments')) return Promise.resolve(reply(200, emptyAssignments));
    if (c.path.endsWith('/board')) return Promise.resolve(reply(200, emptyBoard));
    return Promise.resolve(phase === 'denied' ? reply(denyStatus, {}) : reply(200, phase === 'replaced' ? owner('owner-B', 2) : owner('owner-A', 1)));
  } });
  const run = f.lib.openProjectCoordination(createPorts(f, 'owner-A', writes)); let nextRun;
  try {
    await until(() => !!button('projectCoordination.openCoordinator'), 'drawer initial');
    button('projectCoordination.controls').click();
    const disclosure = document.querySelector('.coordination-authorization'); disclosure.open = true; disclosure.dispatchEvent(new Event('toggle'));
    const field = document.querySelector('input[name="brief"]'); if (!field) throw Error('authorization brief field missing');
    field.value = 'fixture draft A'; field.focus();
    phase = 'denied'; button('projectCoordination.refresh').click();
    await until(() => document.body.textContent.includes(`fixture HTTP ${denyStatus}`) && !!button('projectCoordination.retry'), 'denial shown');
    const denied = { fieldStillMounted: field.isConnected, protected: protectedNode(field), value: field.value,
      retryFocused: document.activeElement === button('projectCoordination.retry') };
    phase = 'same-owner'; button('projectCoordination.retry').click();
    await until(() => !document.body.textContent.includes(`fixture HTTP ${denyStatus}`) && !document.querySelector('dialog')?.hasAttribute('aria-busy'), 'same-owner reauthorization');
    const recovered = { sameField: document.querySelector('input[name="brief"]') === field, value: field.value, protected: protectedNode(field) };
    phase = 'replaced'; button('projectCoordination.refresh').click();
    await until(() => calls.some(c => c.phase === 'replaced' && c.path.endsWith('/coordination') && c.status === 200)
      && !document.querySelector('dialog')?.hasAttribute('aria-busy'), 'new owner binding');
    const replaced = { sameField: document.querySelector('input[name="brief"]') === field, value: field.value, protected: protectedNode(field),
      warning: document.body.textContent.includes('projectCoordination.replacement.draftsKept') };
    field.form?.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })); await sleep(10);
    const countAfterSyntheticSubmit = writes.length;
    document.querySelector('dialog').close(); await run;
    nextRun = f.lib.openProjectCoordination(createPorts(f, 'owner-B', writes));
    await until(() => !!button('projectCoordination.openCoordinator'), 'reopened');
    button('projectCoordination.controls').click(); const newDisclosure = document.querySelector('.coordination-authorization');
    newDisclosure.open = true; newDisclosure.dispatchEvent(new Event('toggle'));
    const fresh = document.querySelector('input[name="brief"]');
    const reopened = { oldDetached: !field.isConnected, freshField: fresh !== field, value: fresh?.value ?? null };
    const checks = { denial_hides_old_draft: denied.protected, same_owner_restores_exact_draft: recovered.sameField && recovered.value === 'fixture draft A' && !recovered.protected,
      changed_owner_disables_old_draft: replaced.protected && replaced.warning, no_grant_after_changed_owner: countAfterSyntheticSubmit === 0,
      reopened_owner_starts_without_old_draft: reopened.oldDetached && reopened.freshField && reopened.value === '' };
    return { case: 'draft-denial-reauthorization-owner-switch', version, denyStatus, denied, recovered, replaced, reopened, writes: countAfterSyntheticSubmit, checks, calls,
      note: 'Synthetic principal and UI, inert evaluated structurally; programmatic submit tests JS revision guard, not native browser inert.' };
  } finally { document.querySelector('dialog')?.close(); await Promise.race([nextRun || run, sleep(500)]); f.dom.window.close(); }
}
(async () => {
  const output = { node: process.version, jsdom: require('jsdom/package.json').version, esbuild: require('esbuild/package.json').version, commits, results: [] };
  for (const [version, sha] of Object.entries(commits)) {
    const code = build(sha);
    for (const [scenario, status] of [[bindingEarlyFailure, undefined], [draftIsolation, 401], [draftIsolation, 403]]) {
      try { output.results.push(await scenario(code, version, status)); }
      catch (e) { output.results.push({ case: scenario.name, version, denyStatus: status, harnessError: String(e.stack || e) }); }
    }
  }
  process.stdout.write(JSON.stringify(output, null, 2) + '\n');
  if (output.results.some(r => r.version === 'candidate' && (r.harnessError || Object.values(r.checks).includes(false)))) process.exitCode = 1;
})().catch(e => { console.error(e.stack || e); process.exitCode = 1; });
