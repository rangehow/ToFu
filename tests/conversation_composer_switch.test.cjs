/* Real retained sidebar -> loadConversation -> composer adapters, with UI/network ports only. */
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const ts = require('typescript');
const {test} = require('node:test');
const base = 'frontend/src/runtime/sections/';
/* Real retained source for named function declarations and top-level
 * constants, so the harness runs the shipped wiring instead of a copy. */
function declarations(path, names) {
  const text = fs.readFileSync(base + path, 'utf8');
  const ast = ts.createSourceFile(path, text, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
  const found = new Map();
  function visit(node) {
    if (ts.isFunctionDeclaration(node) && names.includes(node.name?.text)) {
      found.set(node.name.text, node.getText(ast));
    }
    if (ts.isVariableStatement(node) && node.parent === ast) {
      for (const declaration of node.declarationList.declarations) {
        if (ts.isIdentifier(declaration.name) && names.includes(declaration.name.text)) {
          found.set(declaration.name.text, node.getText(ast));
        }
      }
    }
    ts.forEachChild(node, visit);
  }
  visit(ast);
  assert.deepEqual([...found.keys()].sort(), [...names].sort(), `${path} declarations`);
  return names.map(name => found.get(name)).join('\n');
}
function typed(name, directory = 'frontend/src/conversation/application') {
  const module = {exports: {}};
  const source = fs.readFileSync(`${directory}/${name}.ts`, 'utf8');
  new Function('module', 'exports', ts.transpileModule(source, {compilerOptions: {
    target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS,
  }}).outputText)(module, module.exports);
  return module.exports;
}
function harness({cold = false, text = '', attachment = false, staleCleanup = false,
  outgoing = null, busy = false, turns = 1, catalog = null} = {}) {
  const input = {value: text};
  const timers = [], writes = [], reconciliations = [];
  const settings = {searchMode: 'multi', fetchEnabled: false, codeExecEnabled: false,
    browserEnabled: false, desktopEnabled: false, memoryEnabled: false,
    schedulerEnabled: false, autopilotEnabled: false, activeFlow: '',
    imageGenEnabled: false, imageGenMode: false, humanGuidanceEnabled: false,
    disabledTools: [], toolProfile: 'full', autoTranslate: false};
  const ctx = {console, Promise, setTimeout: (fn, delay) => timers.push({fn, delay}), Date,
    ...settings, _igSelectedModel: '', _igSelectedProviderId: '', _igSelectedCount: 1,
    _igSelectedAspect: '1:1', _igSelectedResolution: '1K',
    convIsBusy: () => busy,
    persistConversationSettings: conv => writes.push({...conv}),
    reconcileConversationCatalogMetadata: id => reconciliations.push(id),
    config: {model: 'gpt-6-astra'}, activeConvId: null,
    conversations: catalog || [{id: 'apk', title: 'APK', model: 'kimi-k3', projectPath: '/your-username/apk',
      _turnSnapshotRequired: cold}],
    projectState: {active: true, path: '/your-username/tofu'},
    pendingImages: attachment ? [{}] : [], pendingPdfTexts: [], pendingVideos: [],
    _pendingLogClean: staleCleanup ? {originalText: 'old pasted logs'} : null,
    document: {getElementById: id => id === 'userInput' ? input : {textContent: ''},
      querySelectorAll: () => [], querySelector: () => null},
    sessionStorage: {setItem() {}, getItem() { return null; }, removeItem() {}},
    renderConversationList() {}, newChat() { ctx.activeConvId = null; },
    runtimeScope: {requestAuthoritativeConversationRender() {},
      ConversationTurnStore: {wakeConversation: async () => {}},
      ConversationTurnRead: {ordered: () => Array.from({length: turns}, () => ({}))}},
    getActiveConv: () => ctx.conversations.find(c => c.id === ctx.activeConvId) || null, _purgeEmptyConvs() {}, _swapActiveConvItem: () => true,
    _conversationDisplayTitle: x => x, t: x => x,
    _resumePendingTranslations() {}, renderPendingQueueUI() {}, _refreshServerQueue() {},
    updateSendButton() {}, debugLog() {}, _updateProjectUI() {},

    renderComposerModelNotice() {}, holdComposerModelNotice() {},

    composerTranslationStatus: {refresh() {}},
    normalizeConversationInteractionModes: () => ({agentMode: 'standard', activeFlow: ''}),
    convAutoTranslate: () => false, _scheduleReflow() {},
    _applyModelUI: model => {ctx.config.model = model;},
    Api: {project: {status: async () => null}, conversations: {get: async () => null}},
    ...typed('conversation-model'), ...typed('conversation-project'),
    ...typed('project-conversation-navigation', 'frontend/src/features'),
  };
  if (outgoing) {
    ctx.conversations.push({id: 'outgoing', title: 'Outgoing', updatedAt: 123,
      model: 'saved-model', projectPath: '/saved-project', ...settings, ...outgoing});
    ctx.activeConvId = 'outgoing';
  }
  for (const name of ['SearchMode', 'FetchEnabled', 'CodeExec', 'Browser', 'Desktop', 'Memory',
    'AgentMode', 'Flow', 'ImageGenTool', 'ImageGen', 'HumanGuidance', 'DisabledTools', 'AutoTranslate']) ctx[`_apply${name}UI`] = () => {};
  ctx._updateAutoApplyUI = () => {};
  let release;
  ctx.hydrateConversationRuntime = async () => {
    await new Promise(resolve => {release = resolve;});
    ctx.conversations[0]._turnSnapshotRequired = false;
  };
  vm.createContext(ctx);
  vm.runInContext([
    declarations('project_state.js', ['_hasProjectComposerDraft', '_conversationProjectController',
      '_restoreConvProject', '_enrichConvProjectContext', 'loadProjectStatus',
      '_saveConvProjectPath', 'clearProject']),
    declarations('main.js', ['_GATEWAY_TOOLS', '_normalizeDisabledToolRules',
      '_conversationModelController', 'restoreConversationSettingsToComposer']),
    declarations('main/main_conv_lifecycle.js', ['_conversationLoadFailureText',
      '_conversationNotFound', '_forgetRestoredConversation',
      '_recoverRestoredConversation', '_projectConversationNavigation',
      'loadConversation']),
  ].join('\n'), ctx);
  const listeners = new Map();
  typed('sidebar', 'frontend/src/application-shell/interactions').installSidebarInteractions(
    {add() {}, listen: (_host, type, listener) => listeners.set(type, listener)},
    {performance: {now: () => 0}}, {}, {activate: id => ctx.loadConversation(id)},
  );
  return {ctx, input, timers, writes, reconciliations,
    flushTimers() { for (const timer of timers.splice(0)) timer.fn(); }, open() {
    listeners.get('pointerdown')({pointerType: 'mouse', button: 0, target: {
      nodeType: 1,
      closest: selector => selector === '.conv-item' ? {dataset: {convId: 'apk'}} : null,
    }});
  }, release: () => release?.()};
}
const settle = () => new Promise(resolve => setImmediate(resolve));

test('a stale cached conversation clears silently when hydration 404s', async () => {
  const h = harness({cold: true, catalog: [
    {id: 'apk', title: 'APK', projectPath: '/your-username/apk',
      _turnSnapshotRequired: true},
  ]});
  const toasts = [];
  h.ctx.showToast = (...args) => toasts.push(args);
  h.ctx.hydrateConversationRuntime = async () => {
    const error = new Error('Conversation not found');
    error.status = 404;
    throw error;
  };
  h.ctx.loadConversation('apk', { restore: true });
  await settle(); await settle();
  assert.deepEqual(toasts, []);
  assert.equal(h.ctx.activeConvId, null);
});

test('a stale restored conversation clears silently and opens the newest', async () => {
  const h = harness({catalog: [
    {id: 'apk', title: 'APK', projectPath: '/your-username/apk',
      _turnSnapshotRequired: false},
  ]});
  const toasts = [];
  h.ctx.showToast = (...args) => toasts.push(args);
  h.ctx.Api.conversations.get = async () => {
    const error = new Error('Conversation not found');
    error.status = 404;
    throw error;
  };
  h.ctx.loadConversation('deleted', {restore: true});
  await settle(); await settle();
  assert.deepEqual(toasts, []);
  assert.equal(h.ctx.activeConvId, 'apk');
});

for (const cold of [false, true]) {
  test(`empty composer restores both saved selections despite stale cleanup (cold=${cold})`, async () => {
    const h = harness({cold, staleCleanup: true});
    h.open(); h.release(); await settle();
    assert.equal(h.ctx.config.model, 'kimi-k3');
    assert.equal(h.ctx.projectState.path, '/your-username/apk');
  });
  for (const draft of [{text: 'unsent'}, {attachment: true}]) {
    // Model restore is draft-gated; saved roots are projected with no draft
    // gate (docs/FRONTEND_ARCHITECTURE.md "Conversation workspace projection").
    test(`real sidebar keeps the draft model while roots follow the conversation ${JSON.stringify(draft)} (cold=${cold})`, async () => {
      const h = harness({cold, ...draft});
      h.open(); h.release(); await settle();
      assert.equal(h.ctx.config.model, 'gpt-6-astra');
      assert.equal(h.ctx.projectState.path, '/your-username/apk');
    });
  }
}

test('warm sidebar selection projects saved roots and requests enrichment once', async () => {
  const h = harness();
  let projections = 0, enrichments = 0;
  h.ctx._updateProjectUI = () => { projections += 1; };
  h.ctx.Api.project.status = async () => { enrichments += 1; return null; };
  h.open(); await settle();
  assert.equal(h.ctx.projectState.path, '/your-username/apk');
  assert.equal(projections, 1);
  assert.equal(enrichments, 1);
});

test('cold sidebar selection reprojects authoritative hydrated roots', async () => {
  const h = harness({cold: true});
  const roots = [];
  h.ctx._updateProjectUI = () => roots.push(h.ctx.projectState.path);
  h.open();
  h.ctx.conversations[0].projectPath = '/authoritative-root';
  h.release(); await settle();
  assert.deepEqual(roots, ['/your-username/apk', '/authoritative-root']);
  assert.equal(h.ctx.projectState.path, '/authoritative-root');
});

/* The same conversation can be visited again (A -> B -> A), so its ID is not
 * a visit token: a late enrichment response from the first visit must not
 * overwrite the current visit's newer branch context. */
test('late first-visit enrichment cannot overwrite the current visit of the same conversation', async () => {
  const pending = [];
  const h = harness({catalog: [
    {id: 'alpha', title: 'Alpha', projectPath: '/p/alpha', projectPaths: ['/p/alpha'],
      _turnSnapshotRequired: false},
    {id: 'beta', title: 'Beta', projectPath: '/p/beta', projectPaths: ['/p/beta'],
      _turnSnapshotRequired: false},
  ]});
  const applied = [];
  h.ctx.runtimeScope.applyProjectGitState = data => applied.push(data.gitBranch);
  h.ctx.Api.project.status = id => new Promise(resolve => pending.push({id, resolve}));
  h.ctx.loadConversation('alpha');
  h.ctx.loadConversation('beta');
  h.ctx.loadConversation('alpha');
  assert.deepEqual(pending.map(request => request.id), ['alpha', 'beta', 'alpha']);
  // The current A visit answers first and is a successful enrichment.
  pending[2].resolve({gitBranch: 'alpha-current'});
  await settle(); await settle();
  assert.deepEqual(applied, ['alpha-current']);
  assert.equal(h.ctx.activeConvId, 'alpha');
  // The first A visit and the intervening B visit answer late.
  pending[0].resolve({gitBranch: 'alpha-stale'});
  pending[1].resolve({gitBranch: 'beta-stale'});
  await settle(); await settle();
  assert.deepEqual(applied, ['alpha-current']);
});

for (const cold of [false, true]) {
  test(`sidebar selection uses snapshot/stream queue without another full read (cold=${cold})`, async () => {
    const h = harness({cold});
    let duplicateReads = 0;
    h.ctx._refreshServerQueue = () => { duplicateReads += 1; };
    h.open(); h.release(); await settle();
    assert.equal(duplicateReads, 0);
  });
}

for (const cold of [false, true]) {
  test(`unchanged outgoing settings skip all deferred persistence work (cold=${cold})`, async () => {
    const h = harness({cold, outgoing: {}, text: 'unsent'});
    const outgoing = h.ctx.getActiveConv();
    const before = {...outgoing};
    h.open(); h.release(); await settle();
    assert.deepEqual(outgoing, before);
    assert.equal(h.timers.length, 0);
    assert.deepEqual(h.writes, []);
    assert.deepEqual(h.reconciliations, []);
    assert.equal(h.ctx.activeConvId, 'apk');
    assert.equal(h.ctx.config.model, 'gpt-6-astra');
    assert.equal(h.ctx.projectState.path, '/your-username/apk');
  });
  test(`changed outgoing tools persist only after switch without activity bump (cold=${cold})`, async () => {
    const h = harness({cold, outgoing: {fetchEnabled: true}, attachment: true});
    const outgoing = h.ctx.getActiveConv();
    h.open(); h.release(); await settle();
    assert.equal(outgoing.fetchEnabled, false);
    assert.equal(outgoing.model, 'saved-model');
    assert.equal(outgoing.projectPath, '/saved-project');
    assert.equal(outgoing.updatedAt, 123);
    assert.equal(h.ctx.activeConvId, 'apk');
    assert.equal(h.timers.length, 1);
    assert.equal(h.timers[0].delay, 0);
    assert.deepEqual(h.writes, []);
    h.flushTimers();
    assert.deepEqual(h.reconciliations, [null]);
    assert.equal(h.writes.length, 1);
    assert.equal(h.writes[0].id, 'outgoing');
    assert.equal(h.writes[0].fetchEnabled, false);
    assert.equal(h.writes[0].updatedAt, 123);
  });
}

for (const cold of [false, true]) {
  /* Clearing the notice on selection collapsed the composer for the whole
   * load and grew it back at first paint, under the freshly pinned tail. */
  test(`selection holds the outgoing model notice for the first commit to replace (cold=${cold})`, async () => {
    const h = harness({cold, outgoing: {}});
    const notices = [];
    h.ctx.holdComposerModelNotice = () => notices.push('hold');
    h.ctx.renderComposerModelNotice = (_node, view) => notices.push(view ? 'render' : 'clear');
    h.open(); h.release(); await settle();
    assert.deepEqual(notices, ['hold']);
  });
}

test('a failed cold load releases the held model notice of its own selection only', async () => {
  for (const reselect of [false, true]) {
    const h = harness({cold: true, outgoing: {}});
    const notices = [];
    h.ctx.holdComposerModelNotice = () => notices.push('hold');
    h.ctx.renderComposerModelNotice = (_node, view) => notices.push(view ? 'render' : 'clear');
    h.ctx.console = {...console, error() {}};
    h.ctx.hydrateConversationRuntime = async () => { throw new Error('offline'); };
    h.open();
    if (reselect) h.ctx.activeConvId = 'outgoing';
    await settle();
    assert.deepEqual(notices, reselect ? ['hold'] : ['hold', 'clear']);
  }
});

test('busy outgoing translation remains frozen and does not create a write', () => {
  const h = harness({outgoing: {autoTranslate: true}, busy: true});
  const outgoing = h.ctx.getActiveConv();
  h.open();
  assert.equal(outgoing.autoTranslate, true);
  assert.equal(h.timers.length, 0);
});

test('idle outgoing translation change is persisted', () => {
  const h = harness({outgoing: {autoTranslate: true}});
  h.open(); h.flushTimers();
  assert.equal(h.writes.length, 1);
  assert.equal(h.writes[0].autoTranslate, false);
});

test('disabled image generation preserves saved image settings without a write', () => {
  const h = harness({outgoing: {imageGenModel: 'saved-image', imageGenCount: 4}});
  const outgoing = h.ctx.getActiveConv();
  h.open();
  assert.equal(outgoing.imageGenModel, 'saved-image');
  assert.equal(outgoing.imageGenCount, 4);
  assert.equal(h.timers.length, 0);
});

test('enabled image generation captures changed selection through deferred persistence', () => {
  const h = harness({outgoing: {imageGenMode: true, imageGenModel: 'saved-image'}});
  h.ctx.imageGenMode = true;
  h.ctx._igSelectedModel = 'new-image';
  h.ctx._igSelectedCount = 3;
  h.open();
  assert.deepEqual(h.writes, []);
  h.flushTimers();
  assert.equal(h.writes.length, 1);
  assert.equal(h.writes[0].imageGenModel, 'new-image');
  assert.equal(h.writes[0].imageGenCount, 3);
});

test('changed empty outgoing shell reconciles metadata but does not upload settings', () => {
  const h = harness({outgoing: {fetchEnabled: true}, turns: 0});
  h.open(); h.flushTimers();
  assert.deepEqual(h.reconciliations, [null]);
  assert.deepEqual(h.writes, []);
});

for (const staleFirst of [true, false]) {
  for (const replacement of ['revisit', 'choice', 'clear']) {
    test(`status refresh rejects earlier view (${replacement}, staleFirst=${staleFirst})`, async () => {
      const h = harness({catalog: [
        {id: 'alpha', title: 'Alpha', projectPath: '/p/alpha'},
        {id: 'beta', title: 'Beta', projectPath: '/p/beta'},
      ]});
      const pending = [], applied = [];
      h.ctx.Api.project.status = id => new Promise(resolve => pending.push({id, resolve}));
      h.ctx.runtimeScope.applyProjectGitState = data => applied.push(data.gitBranch);
      h.ctx.loadConversation('alpha');
      h.ctx.loadProjectStatus();
      const oldStatus = pending[1];
      if (replacement === 'revisit') {
        h.ctx.loadConversation('beta');
        h.ctx.loadConversation('alpha');
      } else if (replacement === 'choice') {
        h.ctx._saveConvProjectPath('/p/chosen', ['/p/extra'], ['/p/extra']);
      } else {
        await h.ctx.clearProject();
      }
      const expectedRoot = replacement === 'choice' ? '/p/chosen'
        : replacement === 'clear' ? '' : '/p/alpha';
      const current = pending.at(-1);
      assert.deepEqual(pending.map(x => x.id), replacement === 'revisit'
        ? ['alpha', 'alpha', 'beta', 'alpha'] : ['alpha', 'alpha', 'alpha']);
      if (staleFirst) {
        oldStatus.resolve({gitBranch: 'stale', path: '/foreign'});
        await settle();
        assert.deepEqual(applied, []);
      }
      current.resolve({gitBranch: 'current', path: '/foreign'});
      await settle();
      assert.deepEqual(applied, ['current']);
      if (!staleFirst) {
        oldStatus.resolve({gitBranch: 'stale', path: '/foreign'});
        await settle();
        assert.deepEqual(applied, ['current']);
      }
      assert.equal(h.ctx.projectState.path, expectedRoot);
      if (replacement === 'choice') {
        assert.equal(h.ctx.projectState.extraRoots[0].path, '/p/extra');
        assert.equal(h.ctx.projectState.extraRoots[0].readOnly, true);
      }
    });
  }
}

for (const staleFirst of [true, false]) {
  test(`cold enrichment belongs to its hydration phase (staleFirst=${staleFirst})`, async () => {
    const h = harness({cold: true});
    const pending = [], applied = [];
    h.ctx.Api.project.status = id => new Promise(resolve => pending.push({id, resolve}));
    h.ctx.runtimeScope.applyProjectGitState = data => applied.push(data.gitBranch);
    h.open();
    h.ctx.loadProjectStatus();
    h.ctx.conversations[0].projectPath = '/hydrated';
    h.ctx.conversations[0].projectPaths = ['/hydrated', '/hydrated-extra'];
    h.ctx.conversations[0].readOnlyPaths = ['/hydrated-extra'];
    h.release(); await settle();
    assert.deepEqual(pending.map(x => x.id), ['apk', 'apk', 'apk']);
    const stale = () => {
      pending[0].resolve({gitBranch: 'cold-stale'});
      pending[1].resolve({gitBranch: 'status-stale'});
    };
    if (staleFirst) { stale(); await settle(); assert.deepEqual(applied, []); }
    pending[2].resolve({gitBranch: 'hydrated-current', path: '/foreign'});
    await settle();
    assert.deepEqual(applied, ['hydrated-current']);
    if (!staleFirst) { stale(); await settle(); }
    assert.deepEqual(applied, ['hydrated-current']);
    assert.equal(h.ctx.projectState.path, '/hydrated');
    assert.equal(h.ctx.projectState.extraRoots[0].path, '/hydrated-extra');
    assert.equal(h.ctx.projectState.extraRoots[0].readOnly, true);
    h.ctx.loadProjectStatus();
    pending[3].resolve({gitBranch: 'refreshed-current'});
    await settle();
    assert.deepEqual(applied, ['hydrated-current', 'refreshed-current']);
    assert.equal(pending.length, 4);
  });
}

test('rejected old hydration cannot supersede the current enrichment', async () => {
  const h = harness({cold: true});
  const pending = [], applied = [];
  h.ctx.Api.project.status = id => new Promise(resolve => pending.push({id, resolve}));
  h.ctx.runtimeScope.applyProjectGitState = data => applied.push(data.gitBranch);
  h.open();
  h.ctx._saveConvProjectPath('/chosen');
  h.release(); await settle();
  assert.equal(pending.length, 2);
  assert.equal(h.ctx.projectState.path, '/chosen');
  pending[1].resolve({gitBranch: 'chosen-current'});
  pending[0].resolve({gitBranch: 'cold-stale'});
  await settle();
  assert.deepEqual(applied, ['chosen-current']);
});

function railMirrorHarness({
  dockOpen = false, hidden = false, clientWidth = 1400, msgMeasure = '820',
  withResizeObserver = true, withRaf = true, withLifecycle = true,
  hasContainer = true, throwOnObserve = false,
} = {}) {
  const state = {dockOpen, hidden, clientWidth, clientWidthReads: 0, reflows: 0};
  const ops = [];
  const makeStyle = (target) => {
    const props = new Map();
    return {
      getPropertyValue: name => props.get(name) ?? '',
      setProperty(name, value) {
        props.set(name, String(value));
        ops.push({target, op: 'set', name, value: String(value)});
      },
      removeProperty(name) {
        props.delete(name);
        ops.push({target, op: 'remove', name});
      },
    };
  };
  const chatInner = {style: makeStyle('chat')};
  const inputInner = {style: makeStyle('input')};
  const cont = {
    get clientWidth() { state.clientWidthReads += 1; return state.clientWidth; },
  };
  const frames = new Map();
  const allFrames = [];
  const cancelled = [];
  let nextFrameId = 0;
  const observers = [];
  const warnings = [];
  const cleanups = [];
  class FakeResizeObserver {
    constructor(callback) {
      this.callback = callback;
      this.observed = [];
      this.disconnected = false;
      observers.push(this);
    }
    observe(target) {
      if (throwOnObserve) throw new Error('observe failed');
      this.observed.push(target);
    }
    disconnect() { this.disconnected = true; }
  }
  const ctx = {
    console: {...console, warn: (...args) => warnings.push(args)},
    document: {
      body: {classList: {contains: name => name === 'conv-dock-open' && state.dockOpen}},
      querySelector: selector => {
        if (selector === '.chat-inner') return chatInner;
        if (selector === '.input-inner') return inputInner;
        if (selector === '.chat-container') return hasContainer ? cont : null;
        return null;
      },
    },
    getComputedStyle: () => ({getPropertyValue: name => name === '--msg-measure' ? msgMeasure : ''}),
    _isComposerHidden: () => state.hidden,
    _reflowDeferredWhileHidden: false,
    _scheduleReflow: () => { state.reflows += 1; },
  };
  if (withResizeObserver) ctx.ResizeObserver = FakeResizeObserver;
  if (withRaf) {
    ctx.requestAnimationFrame = cb => {
      const id = ++nextFrameId;
      frames.set(id, cb);
      allFrames.push({id, cb});
      return id;
    };
    ctx.cancelAnimationFrame = id => {
      cancelled.push(id);
      frames.delete(id);
    };
  }
  if (withLifecycle) {
    ctx.retainedCompositionLifecycle = {add: fn => cleanups.push(fn)};
  }
  vm.createContext(ctx);
  vm.runInContext(declarations('main.js', [
    '_RAIL_MIN_PANE', '_RAIL_GAP', '_RAIL_CAP', '_RAIL_FURNITURE',
    '_MEASURE_FLOOR', '_MEASURE_INSET', '_adaptiveRailWidth',
    '_lastRailPaneWidth', '_railMirrorRaf', '_railMirrorToken',
    '_cancelRailMirrorFrame', '_mirrorRailGeometry', '_installRailGeometryMirror',
  ]), ctx);
  return {
    ctx, state, chatInner, inputInner, cont, ops, frames, cancelled, observers, warnings,
    flushFrames() {
      for (const [id, cb] of [...frames.entries()]) {
        frames.delete(id);
        cb();
      }
    },
    flushAllFramesAdversarially() {
      frames.clear();
      for (const {cb} of allFrames.splice(0)) cb();
    },
    disposeLifecycle() {
      for (const fn of cleanups.splice(0).reverse()) fn();
    },
  };
}

test('rail mirror skips clientWidth when dockOpen is true, clears vars synchronously, and cancels pending rAF', () => {
  const h = railMirrorHarness({dockOpen: false, clientWidth: 1400});
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1400}}]);
  h.flushFrames();
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '480px');
  assert.equal(h.inputInner.style.getPropertyValue('--rail-w'), '480px');

  // Queue a newer RO write, then open the conversation dock synchronously before it runs.
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1100}}]);
  assert.equal(h.frames.size, 1);
  const [pendingId] = h.frames.keys();
  h.state.dockOpen = true;
  h.state.clientWidthReads = 0;
  h.ops.length = 0;

  h.ctx._mirrorRailGeometry();
  assert.equal(h.state.clientWidthReads, 0);
  assert.deepEqual(h.cancelled, [pendingId]);
  assert.equal(h.frames.size, 0);
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '');
  assert.equal(h.chatInner.style.getPropertyValue('--rail-gap'), '');
  assert.equal(h.inputInner.style.getPropertyValue('--rail-w'), '');
  assert.equal(h.inputInner.style.getPropertyValue('--rail-gap'), '');

  // Even an adversarially delivered stale frame cannot overwrite the cleared vars.
  h.flushAllFramesAdversarially();
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '');
  assert.equal(h.inputInner.style.getPropertyValue('--rail-gap'), '');
});

test('rail mirror defers ResizeObserver writes to coalesced rAF, drops superseded updates, and stays quiet when unchanged', () => {
  const h = railMirrorHarness({clientWidth: 1400});
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1400}}]);
  assert.equal(h.state.clientWidthReads, 0);
  assert.deepEqual(h.ops, []);
  assert.equal(h.frames.size, 1);
  const [firstId] = h.frames.keys();

  // A newer RO update cancels the pending frame and leaves only one scheduled write.
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1100}}]);
  assert.deepEqual(h.ops, []);
  assert.deepEqual(h.cancelled, [firstId]);
  assert.equal(h.frames.size, 1);

  h.flushAllFramesAdversarially();
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '239px');
  assert.equal(h.chatInner.style.getPropertyValue('--rail-gap'), '24px');
  assert.equal(h.inputInner.style.getPropertyValue('--rail-w'), '239px');
  assert.equal(h.inputInner.style.getPropertyValue('--rail-gap'), '24px');
  assert.equal(h.ops.length, 4);

  // Unchanged delivery schedules no rAF and performs no style write.
  h.ops.length = 0;
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1100}}]);
  assert.equal(h.frames.size, 0);
  assert.deepEqual(h.ops, []);

  // Returning to the current DOM value before flush cancels the queued write without rescheduling.
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1400}}]);
  assert.equal(h.frames.size, 1);
  const [revertedId] = h.frames.keys();
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1100}}]);
  assert.equal(h.frames.size, 0);
  assert.ok(h.cancelled.includes(revertedId));
  h.flushAllFramesAdversarially();
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '239px');

  // A synchronous call without entries cancels any pending rAF and wins immediately.
  h.ctx._mirrorRailGeometry([{contentRect: {width: 1150}}]);
  assert.equal(h.frames.size, 1);
  const [supersededBySyncId] = h.frames.keys();
  h.state.clientWidth = 1400;
  h.ctx._mirrorRailGeometry();
  assert.ok(h.cancelled.includes(supersededBySyncId));
  assert.equal(h.frames.size, 0);
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '480px');
  h.flushAllFramesAdversarially();
  assert.equal(h.chatInner.style.getPropertyValue('--rail-w'), '480px');

  // Without requestAnimationFrame, RO updates fall back synchronously.
  const noRaf = railMirrorHarness({withRaf: false});
  noRaf.ctx._mirrorRailGeometry([{contentRect: {width: 1400}}]);
  assert.equal(noRaf.chatInner.style.getPropertyValue('--rail-w'), '480px');
  assert.equal(noRaf.inputInner.style.getPropertyValue('--rail-gap'), '24px');
});

test('rail mirror install relies on initial ResizeObserver delivery and cleans up observer and rAF on dispose', () => {
  const h = railMirrorHarness({clientWidth: 1400});
  h.ctx._installRailGeometryMirror();
  assert.equal(h.state.clientWidthReads, 0);
  assert.deepEqual(h.ops, []);
  assert.equal(h.observers.length, 1);
  assert.deepEqual(h.observers[0].observed, [h.cont]);

  h.observers[0].callback([{contentRect: {width: 1400}}]);
  assert.equal(h.frames.size, 1);
  assert.deepEqual(h.ops, []);
  const [pendingId] = h.frames.keys();

  h.disposeLifecycle();
  assert.equal(h.observers[0].disconnected, true);
  assert.equal(h.frames.size, 0);
  assert.deepEqual(h.cancelled, [pendingId]);
  h.flushAllFramesAdversarially();
  assert.deepEqual(h.ops, []);

  // Without ResizeObserver, visible boot mirrors synchronously; hidden boot defers reflow.
  const noRo = railMirrorHarness({withResizeObserver: false, clientWidth: 1400});
  noRo.ctx._installRailGeometryMirror();
  assert.equal(noRo.state.clientWidthReads, 1);
  assert.equal(noRo.chatInner.style.getPropertyValue('--rail-w'), '480px');

  const noRoHidden = railMirrorHarness({withResizeObserver: false, hidden: true});
  noRoHidden.ctx._installRailGeometryMirror();
  assert.equal(noRoHidden.state.clientWidthReads, 0);
  assert.equal(noRoHidden.ctx._reflowDeferredWhileHidden, true);

  // If observe() throws, disconnect, warn, and fall back synchronously when visible.
  const failedRo = railMirrorHarness({throwOnObserve: true, clientWidth: 1400});
  failedRo.ctx._installRailGeometryMirror();
  assert.equal(failedRo.observers[0].disconnected, true);
  assert.equal(failedRo.warnings.length, 1);
  assert.equal(failedRo.chatInner.style.getPropertyValue('--rail-w'), '480px');

  // Absence of retainedCompositionLifecycle is tolerated without throwing.
  const noLifecycle = railMirrorHarness({withLifecycle: false});
  noLifecycle.ctx._installRailGeometryMirror();
  assert.equal(noLifecycle.observers.length, 1);
});
