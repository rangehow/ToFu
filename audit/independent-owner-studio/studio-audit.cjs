/* Independent offline audit, not a product test. Executes the archived production
 * mountWorld -> createWorldLive -> endpoint facades -> real apiTransport chain.
 * The only substitutes are a synthetic push port, fetch, DOM/canvas and frames.
 * Fixtures never contain real project data; fake fetch cannot reach the network. */
const { strict: assert } = require('node:assert');
const { JSDOM } = require('jsdom');
const esbuild = require('esbuild');
const path = require('node:path');
const fs = require('node:fs');

const version = process.env.AUDIT_REV || 'candidate';
if (!['old', 'candidate'].includes(version)) throw Error('AUDIT_REV must be old or candidate');
const treeRoot = process.env.AUDIT_TREES || path.join(__dirname, 'trees');
const src = path.join(treeRoot, version, 'frontend', 'src');
if (!fs.existsSync(path.join(src, 'features/world/app.ts'))) throw Error('Run ./audit/independent-owner-studio/run.sh first');
const built = esbuild.buildSync({
  stdin: { contents: `export { mountWorld } from ${JSON.stringify(path.join(src, 'features/world/app.ts'))};\nexport { createWorldLive } from ${JSON.stringify(path.join(src, 'features/world/live.ts'))};`, resolveDir: src, sourcefile: 'independent-entry.ts', loader: 'ts' },
  bundle: true, platform: 'node', format: 'cjs', target: 'node22', write: false,
  // esbuild CJS cannot provide import.meta.url; assets are inert and are
  // resolved against this synthetic origin, which fake fetch never connects to.
  define: { 'import.meta.url': '"http://fixture.invalid/studio-bundle.js"' },
  loader: { '.css': 'empty' }, logLevel: 'silent',
}).outputFiles[0].text;

const PROJECT = '/fixture/project-A', LEAD = 'lead-fixture-A';
const CAP = { assign: false, sendMessage: false, steerSubagent: false };
const complete = Object.fromEntries(['busy', 'reports', 'decisions', 'documents', 'boards', 'alarms'].map(x => [x, 'complete']));
const fact = { fact: 'busy', key: 'busy-lead', conversationId: LEAD, projectPath: PROJECT, source: 'attempt' };
const snapshot = (seq = 10, facts = [], streamId = 'fixture-stream') => ({ contract: 'tofu.office-facts/v1', streamId, seq, facts, coverage: complete });
const emptyPage = () => ({ conversationId: LEAD, items: [], nextCursor: null, tasks: [], otherCount: 0 });
const reportPage = (title) => ({ ...emptyPage(), items: [{ id: `report-${title}`, kind: 'report', reportKind: 'progress', title, projectPath: PROJECT, createdAt: 1700000000000, source: { conversationId: LEAD, turnId: `turn-${title}`, ordinal: 1 } }] });
function delayed() { let resolve; const promise = new Promise(r => { resolve = r; }); return { promise, resolve }; }
function json(value, status = 200) { return new Response(JSON.stringify(value), { status, headers: { 'Content-Type': 'application/json' } }); }

class FakeHttp {
  constructor({ empty = false, discoveryFailure = false } = {}) {
    this.log = []; this.queues = new Map(); this.empty = empty; this.discoveryFailure = discoveryFailure;
  }
  plan(path, ...replies) { this.queues.set(path, replies); }
  fetch = (url, init = {}) => {
    const parsed = new URL(String(url), 'http://fixture.invalid');
    // Static art and images are never fetched externally. No image is decoded.
    if (!parsed.pathname.startsWith('/api/')) return Promise.resolve(json({ syntheticAsset: true }, 404));
    const rec = { path: parsed.pathname, query: parsed.search, method: init.method || 'GET', signal: init.signal, aborted: false };
    this.log.push(rec);
    if (rec.method !== 'GET') return Promise.reject(new Error(`forbidden non-GET ${rec.method}`));
    init.signal?.addEventListener('abort', () => { rec.aborted = true; }, { once: true });
    const capture = response => { rec.status = response.status; return response; };
    const resolved = response => Promise.resolve(response).then(capture);
    const q = this.queues.get(parsed.pathname);
    if (q?.length) {
      const next = q.shift();
      // Deliberately ignore AbortSignal: this tests whether production fences a
      // transport which has already handed off an uncooperative body/read.
      return Promise.resolve(next?.promise || next).then(capture);
    }
    const unavailable = { projectPath: '', conversationId: '', revision: 0, availability: 'unbound', capabilities: CAP };
    switch (parsed.pathname) {
      case '/api/v4/router/office': return resolved(json(snapshot()));
      case '/api/v4/folders': return resolved(this.discoveryFailure ? json({ error: { message: 'synthetic outage' } }, 503) : json({ items: this.empty ? [] : [{ id: 'folder-A', name: 'Synthetic', projectPath: PROJECT, projectPaths: [PROJECT] }] }));
      case '/api/v4/router': case '/api/v4/router/watchdog': return resolved(this.discoveryFailure ? json({ error: { message: 'synthetic outage' } }, 503) : json(unavailable));
      case '/api/v4/project/coordination': return resolved(json({ projectPath: PROJECT, conversationId: LEAD, revision: 1, availability: 'available', capabilities: CAP }));
      case '/api/v4/project/coordination/conversations': return resolved(json({ conversations: [{ conversationId: LEAD, title: 'Synthetic lead', turnCount: 0, coordinatorId: null, folderId: 'folder-A' }], nextCursor: null, coverage: 'complete' }));
      case '/api/v4/project/coordination/assignments': return resolved(json({ assignments: [], olderCursor: null, newerCursor: null }));
      case '/api/v4/project/coordination/progress': return resolved(json({ projectPath: PROJECT, conversationId: LEAD, bindingRevision: 1, board: null, commitments: [] }));
      case '/api/v4/project/coordination/reports': return resolved(json({ projectPath: PROJECT, conversationId: LEAD, bindingRevision: 1, latest: null, unread: false }));
      case '/api/v4/project/coordination/deliverables': return resolved(json(emptyPage()));
      default: return Promise.reject(new Error(`unhandled fake HTTP: ${rec.method} ${parsed.pathname}${parsed.search}`));
    }
  };
  requests(path) { return this.log.filter(x => x.path === path); }
  printable() { return this.log.map(({ signal, ...rec }) => rec); }
}

function pushPort() {
  const channels = new Map(), reconnects = new Set();
  return {
    subscribe(ch, fn) { if (!channels.has(ch)) channels.set(ch, new Set()); channels.get(ch).add(fn); return () => channels.get(ch).delete(fn); },
    connected: () => true,
    onReconnect(fn) { reconnects.add(fn); return () => reconnects.delete(fn); },
    reconnect() { for (const fn of [...reconnects]) fn(); },
    frame(frame) { for (const fn of [...(channels.get('office') || [])]) fn(frame); },
    hint(frame) { for (const fn of [...(channels.get('project') || [])]) fn(frame); },
    size() { return [...channels.values()].reduce((n, s) => n + s.size, 0) + reconnects.size; },
  };
}
function runtime(http, push) {
  const dom = new JSDOM('<!doctype html><html lang="en"><body><main id="root"></main></body></html>', { url: 'http://fixture.invalid/', pretendToBeVisual: true });
  const w = dom.window;
  const originals = new Map();
  const set = (key, value) => { originals.set(key, Object.getOwnPropertyDescriptor(globalThis, key)); Object.defineProperty(globalThis, key, { value, writable: true, configurable: true }); };
  for (const key of ['window','document','navigator','localStorage','HTMLElement','Element','Node','CustomEvent','MutationObserver','DOMException','HTMLCanvasElement','getComputedStyle']) set(key, key === 'getComputedStyle' ? w.getComputedStyle.bind(w) : w[key]);
  w.HTMLCanvasElement.prototype.getContext = () => null; // scene computes accessible targets without drawing
  w.matchMedia = () => ({ matches: true, media: '', addEventListener() {}, removeEventListener() {} });
  class InertImage { set src(_url) {} decode() { return Promise.reject(new Error('synthetic: image disabled')); } }
  set('Image', InertImage); set('fetch', http.fetch); w.fetch = http.fetch;
  let next = 1, clock = 0; const frames = new Map();
  const raf = fn => { const id = next++; frames.set(id, fn); return id; };
  const cancel = id => frames.delete(id);
  set('requestAnimationFrame', raf); set('cancelAnimationFrame', cancel);
  w.requestAnimationFrame = raf; w.cancelAnimationFrame = cancel;
  const module = { exports: {} };
  new Function('module', 'exports', 'require', built)(module, module.exports, require);
  let live;
  const shell = { push, openConversation() {}, openQuestion() {}, downloadUrl: () => '#fixture', answerPorts: () => undefined, confirmDefault: async () => {}, dock() {}, classic() {} };
  const app = module.exports.mountWorld(w.document.getElementById('root'), shell, { now: () => 1700000000000, live: onChange => (live = module.exports.createWorldLive(onChange, push)) });
  async function settle(rounds = 12) {
    for (let i = 0; i < rounds; i++) {
      await new Promise(resolve => setImmediate(resolve));
      const scheduled = [...frames.values()]; frames.clear(); clock += 17;
      for (const fn of scheduled) fn(clock);
    }
  }
  return {
    dom, w, live, app, settle,
    async open() {
      await settle();
      const target = w.document.querySelector(`[data-target="${LEAD}"]`);
      assert.ok(target, `real scene did not expose lead target: ${w.document.body.innerHTML.slice(0, 2500)}`);
      target.focus(); target.click(); await settle();
      assert.equal(w.document.querySelector('.w-panel-head').hidden, false);
    },
    dump() {
      return { requests: http.printable(), facts: live.state.facts && [...live.state.facts.facts.entries()], state: { loading: live.state.loading, started: live.state.started, error: live.state.error, teams: live.state.teams.map(t => ({ key: t.key, reports: t.reports.status })) }, documents: app.office()?.documents, dom: w.document.getElementById('root').textContent, html: w.document.getElementById('root').innerHTML.slice(0, 9000), active: w.document.activeElement?.outerHTML?.slice(0, 1000) };
    },
    close() { app.dispose(); w.close(); for (const [key, old] of originals) { if (old) Object.defineProperty(globalThis, key, old); else delete globalThis[key]; } },
  };
}

const OFFICE = '/api/v4/router/office', JOURNAL = '/api/v4/project/coordination/deliverables';
const cases = [];
function scenario(name, fn) { cases.push([name, fn]); }

scenario('first office snapshot hangs; reconnect retires it, late old response cannot roll back', async (h, p, r) => {
  const initial = delayed(), recovery = delayed(); h.plan(OFFICE, initial, recovery);
  await r.settle(); assert.equal(h.requests(OFFICE).length, 1);
  assert.equal(r.live.state.loading, true);
  p.reconnect(); await r.settle();
  assert.equal(h.requests(OFFICE).length, 2, 'a reconnect must start a replacement snapshot even if the first never returns');
  assert.equal(h.requests(OFFICE)[0].aborted, true);
  recovery.resolve(json(snapshot(10, [fact]))); await r.settle();
  assert.equal(r.live.state.loading, false);
  assert.equal(r.live.state.facts.facts.has(fact.key), true);
  initial.resolve(json(snapshot(2, []))); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true, 'retired snapshot must not clobber recovery');
});

scenario('ordered delta applies once; duplicate and old seq cannot erase it', async (h, p, r) => {
  await r.settle(); assert.ok(r.live.state.facts);
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 11, state: 'set' }); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true);
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 11, state: 'cleared' });
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 9, state: 'cleared' }); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true);
  assert.equal(h.requests(OFFICE).length, 1, 'duplicate/old frames should not resnapshot');
});

scenario('duplicate reconnects are bounded while recovery is pending', async (h, p, r) => {
  const first = delayed(), recovery = delayed();
  // The optional trailing snapshot has the same stream/sequence AND facts as
  // the recovery snapshot: unlike an incoherent fake server it cannot change
  // state at the same sequence number.
  h.plan(OFFICE, first, recovery, json(snapshot(10, [fact])));
  await r.settle(); p.reconnect(); p.reconnect(); p.reconnect();
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 9, state: 'cleared' });
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 8, state: 'cleared' });
  await r.settle();
  assert.equal(h.requests(OFFICE).length, 2, 'concurrent duplicate reconnect must not start many simultaneous replacements');
  recovery.resolve(json(snapshot(10, [fact]))); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true);
  // A revalidation can schedule one trailing read. Count it in the raw log.
  assert.ok(h.requests(OFFICE).length <= 3, 'reconnect burst must not create an unbounded request train');
});

scenario('new server generation ignores old-stream frames buffered during reconnect', async (h, p, r) => {
  const next = delayed(), oldFact = { ...fact, key: 'old-stream-only' };
  h.plan(OFFICE, json(snapshot(100, [], 'old-stream')), next, json(snapshot(1, [fact], 'new-stream')));
  await r.settle(); p.reconnect(); await r.settle();
  p.frame({ ...oldFact, type: 'office.fact', streamId: 'old-stream', seq: 101, state: 'set' });
  next.resolve(json(snapshot(1, [fact], 'new-stream'))); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true);
  assert.equal(r.live.state.facts.facts.has(oldFact.key), false, 'old generation frame must not leak into the new stream');
  assert.ok(h.requests(OFFICE).length <= 3, 'a stale held frame may trigger at most one resnapshot');
});

scenario('late same-stream older snapshot cannot undo an already applied newer delta', async (h, p, r) => {
  const stale = delayed(); h.plan(OFFICE, json(snapshot(10)), stale);
  await r.settle();
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 11, state: 'set' }); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true);
  p.reconnect(); await r.settle(); stale.resolve(json(snapshot(10))); await r.settle();
  assert.equal(r.live.state.facts.facts.has(fact.key), true, 'snapshot seq 10 cannot roll back a previously published seq 11 fact');
});

scenario('journal reconnect replaces hung read; stale generation cannot overwrite recovered report', async (h, p, r) => {
  const first = delayed(), recovery = delayed(); h.plan(JOURNAL, first, recovery);
  await r.open(); assert.equal(h.requests(JOURNAL).length, 1);
  assert.ok(r.w.document.querySelector('[data-section="progress"] [aria-busy="true"], [data-section="progress"][aria-busy="true"]'));
  p.reconnect(); await r.settle();
  assert.equal(h.requests(JOURNAL).length, 2, 'reconnect must replace an indefinitely hung journal request');
  assert.equal(h.requests(JOURNAL)[0].aborted, true);
  recovery.resolve(json(reportPage('fresh'))); await r.settle();
  assert.match(r.w.document.querySelector('[data-section="progress"]').textContent, /fresh/);
  first.resolve(json(reportPage('stale'))); await r.settle();
  assert.match(r.w.document.querySelector('[data-section="progress"]').textContent, /fresh/);
  assert.doesNotMatch(r.w.document.querySelector('[data-section="progress"]').textContent, /stale/);
});

scenario('close and reopen starts a new journal and fences the old one', async (h, p, r) => {
  const first = delayed(), second = delayed(); h.plan(JOURNAL, first, second);
  await r.open(); r.w.document.querySelector('.w-panel-close').click(); await r.settle();
  assert.equal(h.requests(JOURNAL)[0].aborted, true);
  await r.open(); assert.equal(h.requests(JOURNAL).length, 2);
  second.resolve(json(reportPage('after-reopen'))); await r.settle();
  first.resolve(json(reportPage('before-close'))); await r.settle();
  const text = r.w.document.querySelector('[data-section="progress"]').textContent;
  assert.match(text, /after-reopen/); assert.doesNotMatch(text, /before-close/);
});

scenario('journal cancel and disposal abort pending work, ignore late replies and unsubscribe', async (h, p, r) => {
  const first = delayed(), retry = delayed(); h.plan(JOURNAL, first, retry);
  await r.open(); const cancel = r.w.document.querySelector('[data-section="progress"] button'); assert.ok(cancel);
  cancel.click(); await r.settle(); assert.equal(h.requests(JOURNAL)[0].aborted, true);
  assert.match(r.w.document.querySelector('[data-section="progress"]').textContent, /world\.brief\.failed/);
  first.resolve(json(reportPage('after-cancel'))); await r.settle();
  assert.doesNotMatch(r.w.document.querySelector('[data-section="progress"]').textContent, /after-cancel/);
  r.w.document.querySelector('[data-section="progress"] button').click(); await r.settle();
  assert.equal(h.requests(JOURNAL).length, 2);
  r.app.dispose(); assert.equal(h.requests(JOURNAL)[1].aborted, true); assert.equal(p.size(), 0);
  const count = h.log.length; retry.resolve(json(reportPage('after-dispose'))); p.reconnect(); await r.settle();
  assert.equal(h.log.length, count); assert.equal(r.w.document.getElementById('root').children.length, 0);
});

scenario('stop aborts a hung office baseline and releases its push listeners', async (h, p, r) => {
  const pending = delayed(); h.plan(OFFICE, pending); await r.settle();
  assert.equal(h.requests(OFFICE).length, 1); assert.ok(p.size() > 0);
  r.app.dispose(); assert.equal(h.requests(OFFICE)[0].aborted, true); assert.equal(p.size(), 0);
  const count = h.log.length;
  pending.resolve(json(snapshot(10, [fact]))); p.reconnect();
  p.frame({ ...fact, type: 'office.fact', streamId: 'fixture-stream', seq: 11, state: 'set' });
  await r.settle(); assert.equal(h.log.length, count);
  assert.equal(r.w.document.getElementById('root').children.length, 0);
  assert.equal(r.live.state.facts, null, 'a disposed baseline cannot publish its late result');
});

scenario('journal retry keeps focus across loading and a repeated failure', async (h, p, r) => {
  const retryRead = delayed(); h.plan(JOURNAL, json({ error: { message: 'synthetic unavailable' } }, 503), retryRead);
  await r.open(); const retry = r.w.document.querySelector('[data-section="progress"] .w-empty-note button'); assert.ok(retry);
  retry.focus(); retry.click(); await r.settle();
  const stop = r.w.document.querySelector('[data-section="progress"] button'); assert.ok(stop);
  assert.equal(r.w.document.activeElement, stop, 'retry focus must move to the loading Stop control');
  retryRead.resolve(json({ error: { message: 'synthetic unavailable' } }, 503)); await r.settle();
  assert.equal(r.w.document.activeElement, r.w.document.querySelector('[data-section="progress"] .w-empty-note button'), 'failure must return focus to Retry');
});

scenario('journal 503 warning survives identical repaint and retains retry DOM/focus', async (h, p, r) => {
  h.plan(JOURNAL, json({ error: { message: 'synthetic read failure' } }, 503));
  await r.open();
  const section = r.w.document.querySelector('[data-section="progress"]');
  assert.match(section.textContent, /world\.brief\.failed/); assert.match(section.textContent, /HTTP 503/);
  const retry = section.querySelector('.w-empty-note button'); assert.ok(retry); retry.focus();
  r.app.route('/fixture/same'); await r.settle();
  assert.equal(r.w.document.querySelector('[data-section="progress"] .w-empty-note button'), retry, 'identical repaint must preserve node identity');
  assert.equal(r.w.document.activeElement, retry, 'identical repaint must preserve focus');
});

for (const status of [401, 403]) scenario(`journal HTTP ${status} redacts previously visible journal and shows a reason`, async (h, p, r) => {
  h.plan(JOURNAL, json(reportPage('visible-before-denial')), json({ error: { message: 'synthetic denial' } }, status));
  await r.open();
  assert.match(r.w.document.querySelector('.w-brief').textContent, /visible-before-denial/);
  p.hint({ kind: 'lead_deliverable', conversationId: LEAD }); await r.settle();
  const brief = r.w.document.querySelector('.w-brief');
  assert.doesNotMatch(brief.textContent, /visible-before-denial/, 'an explicitly denied journal must not continue displaying cached items');
  assert.match(brief.textContent, new RegExp(`HTTP ${status}`));
});

for (const status of [401, 403]) scenario(`report ${status} must not leave the previously readable report in Studio`, async (h, p, r) => {
  const reports = '/api/v4/project/coordination/reports';
  h.plan(reports, json({ projectPath: PROJECT, conversationId: LEAD, bindingRevision: 1, unread: true,
    latest: { turnId: 'turn-private-fixture', ordinal: 1, title: 'private-fixture-report', kind: 'progress', createdAt: 1700000000000, content: 'private-fixture-body' } }),
  json({ error: { message: 'synthetic denial' } }, status));
  const waiting = delayed(); h.plan(JOURNAL, waiting);
  await r.open();
  assert.match(r.w.document.querySelector('.w-brief').textContent, /private-fixture-report/);
  p.hint({ kind: 'coordinator_report', projectKey: PROJECT }); await r.settle();
  assert.equal(r.live.state.teams[0].reports.status, 'error');
  assert.doesNotMatch(r.w.document.querySelector('.w-brief').textContent, /private-fixture-report/, `${status} is denial evidence, not merely offline cached data`);
  assert.equal(r.app.office().documents.length, 0, 'denied report must not remain a document target');
});

scenario('empty journal is not represented as an HTTP failure', async (h, p, r) => {
  await r.open(); const section = r.w.document.querySelector('[data-section="progress"]');
  assert.match(section.textContent, /world\.brief\.noTimeline/);
  assert.doesNotMatch(section.textContent, /world\.brief\.failed|HTTP 503/);
  assert.equal(section.querySelector('button'), null);
});

scenario('empty office uses the no-teams empty state', async (h, p, r) => {
  await r.settle();
  assert.equal(r.live.state.error, 'no-teams');
  assert.equal(r.w.document.querySelector('.w-empty').hidden, false);
});

scenario('discovery outage must not be represented as an ordinary empty office', async (h, p, r) => {
  await r.settle();
  assert.notEqual(r.live.state.error, 'no-teams', '503s from all discovery endpoints must remain distinguishable from an empty office');
});

(async () => {
  let passed = 0, failed = 0;
  console.log(`AUDIT_REV=${version} Node=${process.version} jsdom=${require('jsdom/package.json').version} esbuild=${esbuild.version}`);
  for (const [name, fn] of cases) {
    const h = new FakeHttp(name.startsWith('discovery outage') ? { discoveryFailure: true }
      : name.startsWith('empty office') ? { empty: true } : {});
    const p = pushPort(); let r;
    try {
      // Defer mounting until after scenario-specific plans are installed: runtime
      // queues startup in a microtask for case setup, preserving real mountWorld.
      let make; const lazy = new Proxy({}, { get(_target, prop) { if (!make) make = runtime(h, p); return make[prop]; } });
      r = lazy; await fn(h, p, lazy);
      passed++; console.log(`PASS ${name}`);
    } catch (e) {
      failed++; console.log(`FAIL ${name}\n${e.stack}`);
      if (r) { try { console.log('COUNTEREXAMPLE ' + JSON.stringify(r.dump())); } catch (dumpError) { console.log(`COUNTEREXAMPLE_ERROR ${dumpError.stack}`); } }
    } finally { if (r) { try { r.close(); } catch (e) { console.log(`CLEANUP_ERROR ${e.stack}`); failed++; } } }
  }
  console.log(`RESULT ${version}: ${passed} passed; ${failed} failed`);
  if (failed) process.exitCode = 1;
})().catch(e => { console.error(e.stack); process.exitCode = 2; });
