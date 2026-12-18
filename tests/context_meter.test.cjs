const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const ts = require('typescript');
const { JSDOM } = require('jsdom');
// Relative imports resolve like the bundler: `<name>.ts`, else `<name>/index.ts`.
function resolveTs(fromFile, name) {
  const base = path.resolve(path.dirname(fromFile), name);
  return fs.existsSync(base + '.ts') ? base + '.ts' : path.join(base, 'index.ts');
}
function load(file) {
  const result = { exports: {} };
  const source = ts.transpileModule(fs.readFileSync(file, 'utf8'), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 } }).outputText;
  new Function('require', 'module', 'exports', source)((name) => name.startsWith('.') ? load(resolveTs(file, name)) : require(name), result, result.exports);
  return result.exports;
}
const { createContextMeter } = load(path.resolve('frontend/src/features/conversation-bar/context-meter.ts'));
const { cancelledCompactionNotice, createScheduledCompactions, readCancelledCompaction, scheduledCompactionNotice } = load(path.resolve('frontend/src/features/conversation-bar/scheduled-compaction.ts'));
function setup(overrides = {}) {
  const dom = new JSDOM('<div id="convStatusStrip"><button id="projectBar">Project</button><div id="bgActivity"></div><button id="turnNav">Turns</button></div><button id="outside">Outside</button>');
  const doc = dom.window.document;
  let snapshot = { used: 12500, limit: 100000, known: true, exact: false, pctRaw: .125, pct: 13, zone: 'ok', compactions: 3, convId: 'c1', busy: false, hasHistory: true, ...overrides };
  const commands = [];
  const meter = createContextMeter({ host: doc.querySelector('#convStatusStrip'), translate: (_, fallback) => fallback, read: () => snapshot, onCompact: id => commands.push(['compact', id]), onHistory: id => commands.push(['history', id]) });
  meter.el.getClientRects = () => [{ width: 100 }];
  return { dom, doc, meter, commands, update: values => { snapshot = { ...snapshot, ...values }; meter.update(snapshot); } };
}
test('native linear control follows project, keeps stable nodes and normalized fill', () => {
  const { meter, doc, update } = setup();
  assert.equal(meter.el.tagName, 'BUTTON');
  assert.deepEqual([...doc.querySelector('#convStatusStrip').children].map(el => el.id), ['projectBar', 'contextHealthBar', 'bgActivity', 'turnNav']);
  assert.equal(meter.el.querySelector('svg'), null);
  assert.equal(meter.el.querySelector('.ctx-meter-label').textContent, 'Context');
  assert.equal(meter.el.style.getPropertyValue('--ctx-fill'), '12.50%');
  const fill = meter.el.querySelector('.ctx-meter-fill');
  update({ pctRaw: 2, pct: 100, zone: 'crit' });
  assert.equal(meter.el.style.getPropertyValue('--ctx-fill'), '100.00%');
  assert.equal(meter.el.dataset.zone, 'crit');
  assert.equal(meter.el.querySelector('.ctx-meter-fill'), fill);
  update({ compacting: true, compactionPending: true });
  assert.equal(meter.el.dataset.compacting, '1');
  assert.match(meter.el.getAttribute('aria-label'), /Compacting/);
  update({ compacting: false, compactionPending: false });
  assert.equal(meter.el.dataset.compacting, undefined);
  meter.destroy();
});
test('deliberate details show full counts, estimates and actions; Escape and Close restore focus', () => {
  const { meter, doc, dom, commands } = setup();
  meter.el.click();
  const panel = doc.querySelector('#ctxBarPopover');
  assert.equal(panel.getAttribute('role'), 'dialog');
  assert.deepEqual([...panel.querySelectorAll('dd')].map(el => el.textContent), ['12500', '100000 · Estimated', '3']);
  assert.equal(doc.activeElement, panel.querySelector('.ctx-pop-compact'));
  doc.dispatchEvent(new dom.window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  assert.equal(doc.activeElement, meter.el);
  assert.equal(doc.querySelector('#ctxBarPopover'), null);
  meter.el.click();
  doc.querySelector('.ctx-pop-compact').click();
  assert.deepEqual(commands, [['compact', 'c1']]);
  meter.el.click();
  doc.querySelector('.ctx-pop-history').click();
  assert.deepEqual(commands[1], ['history', 'c1']);
  meter.el.click();
  doc.querySelector('.ctx-pop-close').click();
  assert.equal(doc.activeElement, meter.el);
  meter.destroy();
});
test('unknown and busy details stay reachable; navigation, outside focus and destroy close disclosure', () => {
  const { meter, doc, update } = setup({ used: 0, limit: null, known: false, busy: true, hasHistory: false, zone: 'unknown' });
  meter.el.click();
  assert.deepEqual([...doc.querySelectorAll('dd')].map(el => el.textContent), ['Unknown', 'Unknown', '3']);
  // A running task schedules the compaction for its next model call instead of refusing it.
  const action = doc.querySelector('.ctx-pop-compact');
  assert.equal(doc.activeElement, action);
  assert.equal(action.disabled, false);
  assert.equal(action.textContent, 'Compact at the next model call');
  assert.equal(doc.querySelector('.ctx-pop-status').hidden, true);
  update({ convId: 'c2' });
  assert.equal(doc.querySelector('#ctxBarPopover'), null);
  meter.el.click();
  doc.querySelector('#outside').focus();
  assert.equal(meter.el.getAttribute('aria-expanded'), 'false');
  meter.openLiveSummary('c2');

  update({ convId: 'c3', compacting: false, compactionPending: true });
  assert.equal(doc.querySelector('.ctx-live-summary'), null);
  meter.openLiveSummary('c2');
  assert.equal(doc.querySelector('.ctx-live-summary'), null);
  meter.el.click();
  assert.equal(doc.querySelector('.ctx-pop-compact').disabled, true);
  update({ convId: 'c2', compactionPending: false });
  meter.openLiveSummary('c2');
  meter.appendLiveSummary('other', 'ignored');
  meter.appendLiveSummary('c2', '<b>plain</b>');
  assert.equal(doc.querySelector('.ctx-live-summary-body').textContent, '<b>plain</b>');
  assert.equal(doc.querySelector('.ctx-live-summary-body b'), null);
  meter.el.click();
  meter.destroy();
  assert.equal(doc.querySelector('#ctxBarPopover, #ctxLiveSummary, #contextHealthBar'), null);
});

test('manual command deduplicates POSTs and offscreen summary events cannot reopen another conversation', async () => {
  const vm = require('node:vm');
  const { dom, doc } = setup();
  doc.querySelector('#contextHealthBar').remove();
  const requests = [], toasts = [], subscriptions = new Map();
  const conversations = [{ id:'a' }, { id:'b' }];
  const runtimeScope = {
    ConversationTurnRead:{ state:() => ({}), ordered:() => [] },
    requestAuthoritativeConversationRender() {},
    getCompactionHistory:() => [],
  };
  const sandbox = vm.createContext({
    runtimeScope, window:dom.window, document:doc, createContextMeter,
    createScheduledCompactions, scheduledCompactionNotice, readCancelledCompaction, cancelledCompactionNotice,
    getConvById:id => conversations.find(c => c.id === id), activeConvId:'a',
    config:{ model:'test' }, convIsBusy:() => false,
    requestAnimationFrame:callback => callback(), console,
    Api:{compactions:{compactNow:id => new Promise(resolve => requests.push({id,resolve}))}},
    pushSubscribe:(_channel,id,handler) => subscriptions.set(id,handler),
    pushUnsubscribe:(_channel,id) => subscriptions.delete(id),
    showToast:(...args) => toasts.push(args),
  });
  vm.runInContext(fs.readFileSync('frontend/src/runtime/sections/context-bar.js','utf8'),sandbox);
  runtimeScope.updateContextBar();
  const first = runtimeScope.runManualCompaction('a');
  await runtimeScope.runManualCompaction('a');
  assert.equal(requests.length,1);
  const oldEvents = subscriptions.get('a');
  oldEvents({type:'summary_start'});
  assert.ok(doc.querySelector('.ctx-live-summary'));
  sandbox.activeConvId = 'b'; runtimeScope.updateContextBar();
  assert.equal(doc.querySelector('.ctx-live-summary'),null);
  oldEvents({type:'summary_start'});
  assert.equal(doc.querySelector('.ctx-live-summary'),null);
  assert.equal(doc.querySelector('#contextHealthBar').dataset.compacting,undefined);
  doc.querySelector('#contextHealthBar').click();
  assert.equal(doc.querySelector('.ctx-pop-compact').disabled,true);
  await runtimeScope.runManualCompaction('b');
  assert.equal(requests.length,1);
  requests[0].resolve({ok:false,code:'nothing_to_compact'}); await first;
  assert.equal(subscriptions.size,0);
  assert.equal(toasts.length,1);
  const second = runtimeScope.runManualCompaction('b');
  subscriptions.get('b')({type:'summary_start'});
  oldEvents({type:'summary_start'});
  assert.ok(doc.querySelector('.ctx-live-summary'));
  assert.equal(doc.querySelector('#contextHealthBar').dataset.compacting,'1');
  requests[1].resolve({ok:false,code:'nothing_to_compact'}); await second;
  assert.equal(doc.querySelector('.ctx-live-summary'),null);
  dom.window.close();
});

test('a protected conversation shows its scheduled compaction until the next run settles', async () => {
  const vm = require('node:vm');
  const { dom, doc } = setup();
  doc.querySelector('#contextHealthBar').remove();
  const toasts = [], reloads = [];
  const conversation = { id:'router', busy:false, turns:[{}, {}] };
  const runtimeScope = {
    ConversationTurnRead:{ state:() => ({}), ordered:conv => conv.turns },
    requestAuthoritativeConversationRender() { reloads.push('render'); },
    getCompactionHistory:() => [],
  };
  const sandbox = vm.createContext({
    runtimeScope, window:dom.window, document:doc, createContextMeter,
    createScheduledCompactions, scheduledCompactionNotice, readCancelledCompaction, cancelledCompactionNotice,
    getConvById:id => (id === 'router' ? conversation : null), activeConvId:'router',
    config:{ model:'test' }, convIsBusy:conv => Boolean(conv && conv.busy),
    requestAnimationFrame:callback => callback(), console,
    hydrateConversationRuntime:async () => { reloads.push('hydrate'); },
    Api:{compactions:{compactNow:async () => ({ ok:true, scheduled:true, alreadyScheduled:false,
      requestId:'r1', requestedAt:1, protection:'coordinator', appliesAt:'next_reply' })}},
    showToast:(...args) => toasts.push(args),
  });
  vm.runInContext(fs.readFileSync('frontend/src/runtime/sections/context-bar.js','utf8'),sandbox);
  await runtimeScope.runManualCompaction('router');
  // Nothing was rewritten: no reload, one informational toast.
  assert.deepEqual(reloads, []);
  assert.equal(toasts.length, 1);
  assert.match(toasts[0][0], /^Compaction scheduled/);
  assert.equal(toasts[0][1], 'info');
  const bar = doc.querySelector('#contextHealthBar');
  assert.equal(bar.dataset.compactionScheduled, '1');
  bar.click();
  const action = doc.querySelector('.ctx-pop-compact');
  assert.equal(doc.querySelector('.ctx-pop-status').textContent, 'Compaction scheduled for the next reply');
  assert.equal(action.textContent, 'Cancel scheduled compaction');
  assert.equal(action.disabled, false);
  conversation.busy = true; conversation.turns.push({}, {}); runtimeScope.updateContextBar();
  assert.equal(bar.dataset.compactionScheduled, '1');
  conversation.busy = false; runtimeScope.updateContextBar();
  assert.equal(bar.dataset.compactionScheduled, undefined);
  assert.equal(action.textContent, 'Compact context now');
  dom.window.close();
});

test('a busy conversation schedules for the next model call and can withdraw it', async () => {
  const vm = require('node:vm');
  const { dom, doc } = setup();
  doc.querySelector('#contextHealthBar').remove();
  const toasts = [], posts = [], cancels = [];
  const conversation = { id:'worker', busy:true, turns:[{}, {}] };
  let cancelReply = { ok:true, cancelled:true, applying:false };
  const runtimeScope = {
    ConversationTurnRead:{ state:() => ({}), ordered:conv => conv.turns },
    requestAuthoritativeConversationRender() {},
    getCompactionHistory:() => [],
  };
  const sandbox = vm.createContext({
    runtimeScope, window:dom.window, document:doc, createContextMeter,
    createScheduledCompactions, scheduledCompactionNotice, readCancelledCompaction, cancelledCompactionNotice,
    getConvById:id => (id === 'worker' ? conversation : null), activeConvId:'worker',
    config:{ model:'test' }, convIsBusy:conv => Boolean(conv && conv.busy),
    requestAnimationFrame:callback => callback(), console:{ ...console, warn() {} },
    Api:{compactions:{
      compactNow:async id => { posts.push(id); return { ok:true, scheduled:true, alreadyScheduled:false,
        requestId:'r2', requestedAt:1, protection:null, appliesAt:'next_model_call' }; },
      cancelScheduled:async (id, requestId) => {
        cancels.push([id, requestId]);
        if (cancelReply instanceof Error) throw cancelReply;
        return cancelReply;
      },
    }},
    showToast:(...args) => toasts.push(args),
  });
  vm.runInContext(fs.readFileSync('frontend/src/runtime/sections/context-bar.js','utf8'),sandbox);
  runtimeScope.updateContextBar();
  const bar = doc.querySelector('#contextHealthBar');
  bar.click();
  const action = doc.querySelector('.ctx-pop-compact');
  assert.equal(action.textContent, 'Compact at the next model call');
  action.click();
  await new Promise(resolve => setImmediate(resolve));
  // The running Turn is never refused or reloaded; the request waits on the server.
  assert.deepEqual(posts, ['worker']);
  assert.match(toasts[0][0], /before its next model call/);
  assert.equal(bar.dataset.compactionScheduled, '1');
  assert.match(bar.getAttribute('aria-label'), /scheduled for the next model call/);
  bar.click();
  assert.equal(doc.querySelector('.ctx-pop-status').textContent, 'Compaction scheduled for the next model call');
  assert.equal(action.textContent, 'Cancel scheduled compaction');
  // A failed cancellation keeps the acknowledgment and says so.
  cancelReply = new Error('offline');
  action.click();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(toasts.at(-1), ['Could not cancel the scheduled compaction', 'error']);
  assert.equal(bar.dataset.compactionScheduled, '1');
  cancelReply = { ok:true, cancelled:true, applying:false };
  bar.click(); action.click();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(cancels, [['worker', 'r2'], ['worker', 'r2']]);
  assert.deepEqual(toasts.at(-1), ['Scheduled compaction cancelled', 'success']);
  assert.equal(bar.dataset.compactionScheduled, undefined);
  bar.click();
  assert.equal(action.textContent, 'Compact at the next model call');
  assert.equal(doc.querySelector('.ctx-pop-status').hidden, true);
  dom.window.close();
});

test('context throughput follows opencode turn-step decode windows', () => {
  const vm = require('node:vm');
  const serving = load(path.resolve('frontend/src/conversation/presentation/turn-serving-route.ts'));

  const readTps = turns => {
    const dom = new JSDOM('<div id="convStatusStrip"></div>');
    const runtimeScope = {
      ConversationTurnRead: { state: () => ({}), ordered: () => turns },
      getCompactionHistory: () => [],
    };
    const sandbox = vm.createContext({
      runtimeScope, window: dom.window, document: dom.window.document,
      createContextMeter, createScheduledCompactions, scheduledCompactionNotice,
      readCancelledCompaction, cancelledCompactionNotice,
      getConvById: () => ({ id: 'c1', model: 'fixture-model', provider_id: 'fixture' }),
      activeConvId: 'c1', config: { model: 'fixture-model', provider_id: 'fixture' },
      convIsBusy: () => false, requestAnimationFrame: callback => callback(), console,
      isAgentApiRound: serving.isAgentApiRound,
      latestAgentApiRoundUsage: serving.latestAgentApiRoundUsage,
      agentApiRoundCount: serving.agentApiRoundCount,
      Api: {
        conversations: { workingFacts: () => {}, saveWorkingFact: () => {}, workingFactConsumers: () => {} },
        compactions: {},
      },
    });
    vm.runInContext(fs.readFileSync('frontend/src/runtime/sections/context-bar.js', 'utf8'), sandbox);
    const tps = runtimeScope.contextUsageSummary().tokensPerSec;
    dom.window.close();
    return tps;
  };

  const round = (n, tokens, streamMs, ttftMs, extra = {}) => ({
    round: n,
    kind: 'agent',
    usage: {
      completion_tokens: tokens,
      ...(streamMs === undefined ? {} : { stream_elapsed_ms: streamMs }),
      ...(ttftMs === undefined ? {} : { ttft_ms: ttftMs }),
      ...extra,
    },
  });
  // Wall-clock Turn bounds include hours of tool time and must never enter the rate.
  const turn = projection => ({
    actor: 'assistant', turnId: 't1', createdAt: 1000, updatedAt: 90000000,
    projection: { usage: { cost_usd: 0 }, ...projection },
  });
  const close = (actual, expected) => assert.ok(
    typeof actual === 'number' && Math.abs(actual - expected) < 1e-9,
    `expected ${expected}, got ${actual}`);

  // Opencode: 65 tokens over the 5s the provider spent streaming them, not the
  // 10s that include waiting for the first token or the Turn's wall clock.
  const timed = [
    round(1, 25, 4000, 2000, { reasoning_tokens: 5 }),
    round(2, 40, 4000, 1000),
  ];
  close(readTps([turn({
    apiRounds: timed,
    segments: [{ type: 'thinking', llmRound: 0, text: 'reasoning' }],
  })]), 13);

  // Steps recorded without a first token count their whole request window.
  close(readTps([turn({
    apiRounds: [round(1, 25, 4000), round(2, 40, 4000, 1000)],
    segments: [],
  })]), 65 / 7);

  // A buffered burst after the first token falls back to its request window;
  // a normally streamed step keeps its decode window.
  close(readTps([turn({
    apiRounds: [
      round(1, 236, 3613, 3600, { reasoning_tokens: 200 }),
      round(2, 300, 4000, 1000),
    ],
    segments: [{ type: 'thinking', llmRound: 0, text: 'x'.repeat(2000) }],
  })]), 536 / 6.613);

  // Hidden reasoning (shorter streamed summary than reported reasoning tokens)
  // counts the request window; fully streamed reasoning keeps the decode window.
  close(readTps([turn({
    apiRounds: [round(1, 4300, 23000, 20000, { reasoning_tokens: 4000 })],
    segments: [{ type: 'thinking', llmRound: 0, text: 'Planned the patch.' }],
  })]), 4300 / 23);
  close(readTps([turn({
    apiRounds: [round(1, 4300, 23000, 20000, { reasoning_tokens: 4000 })],
    segments: [{ type: 'thinking', llmRound: 0, text: 'x'.repeat(16000) }],
  })]), 4300 / 3);
  // The final round's thinking mirrors into the terminal segment without llmRound.
  close(readTps([turn({
    apiRounds: [round(1, 4300, 23000, 20000, { reasoning_tokens: 4000 })],
    segments: [{ type: 'thinking', terminal: true, text: 'x'.repeat(16000) }],
  })]), 4300 / 3);

  // Compaction and discarded billing rows are accounting-only, never steps.
  close(readTps([turn({
    apiRounds: [
      ...timed,
      { round: 3, kind: 'compaction', usage: { completion_tokens: 99999, stream_elapsed_ms: 1000, ttft_ms: 900 } },
      { round: 4, kind: 'agent', tag: 'DISCARDED', usage: { completion_tokens: 7777, stream_elapsed_ms: 500 } },
    ],
    segments: [{ type: 'thinking', llmRound: 0, text: 'reasoning' }],
  })]), 13);

  // Missing stream boundaries yield no reading (never a wall-clock estimate);
  // a legacy projection without apiRounds uses its aggregate request window.
  assert.equal(readTps([turn({ apiRounds: [round(1, 10)], lastRoundUsage: { tokensOut: 10 } })]), null);
  close(readTps([turn({ usage: { completion_tokens: 69, stream_elapsed_ms: 1000 } })]), 69);

  // Older browser snapshots keep only the aggregate request window; they fall
  // back to it instead of losing the reading after a Turn settles.
  close(readTps([turn({
    apiRounds: [round(1, 40), round(2, 60)],
    usage: { completion_tokens: 100, stream_elapsed_ms: 2000 },
  })]), 50);
});
