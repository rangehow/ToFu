/** Restart observation cannot outlive its attempt or overlap slow reads. */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const Module = require('node:module');
const { runInNewContext } = require('node:vm');
const ts = require('typescript');
const ownerPath = path.resolve(__dirname, '../frontend/src/features/settings/restart-preparation.ts');
const compiled = ts.transpileModule(fs.readFileSync(ownerPath, 'utf8'), {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, esModuleInterop: true },
});
const owner = new Module(ownerPath, module);
owner.filename = ownerPath;
owner.paths = Module._nodeModulePaths(path.dirname(ownerPath));
owner._compile(compiled.outputText, ownerPath);
const { watchRestartPreparation } = owner.exports;
const settle = () => new Promise(resolve => setImmediate(resolve));

async function withTimers(run) {
  const originalSet = global.setTimeout;
  const originalClear = global.clearTimeout;
  const timers = new Map();
  let next = 0;
  global.setTimeout = (callback, delay) => {
    assert.equal(delay, 2000);
    const id = ++next;
    timers.set(id, callback);
    return id;
  };
  global.clearTimeout = id => timers.delete(id);
  const tick = () => {
    assert.equal(timers.size, 1);
    const [id, callback] = timers.entries().next().value;
    timers.delete(id);
    callback();
  };
  try { await run(timers, tick); }
  finally { global.setTimeout = originalSet; global.clearTimeout = originalClear; }
}

const response = (phase, updatedAt = 10) => ({ record: { preparation: { phase, updatedAt, elapsedSeconds: 20 } } });

test('confirmed restart restores the shell once even when the progress card is absent', () => {
  const file = 'frontend/src/runtime/sections/update.js';
  const source = ts.createSourceFile(file, fs.readFileSync(file, 'utf8'), ts.ScriptTarget.Latest);
  const succeed = source.statements.find(node => ts.isFunctionDeclaration(node) && node.name?.text === '_restartSucceed');
  assert.ok(succeed);
  const order = [];
  const window = new EventTarget();
  window.addEventListener('tofu:boot-ready', () => order.push('ready'));
  const complete = runInNewContext(`(${succeed.getText(source)})`, {
    window, Event,
    document: { getElementById: () => null },
    _restartDone: false, _restartActive: true,
    _restartStopTimers: () => {},
    _restartEndAvailabilityScope: reachable => order.push(reachable),
    _restartSetControlsBusy: () => {},
    _restartCodeVerdict: () => 'unknown',
    recordRestartDiagnostic: () => {},
    offerRestartReload: () => {},
    t: key => key,
  });
  complete('', {});
  complete('', {});
  assert.deepEqual(order, [true, 'ready']);
});

test('stopping an attempt ignores its slow response and leaves no timer', async () => {
  await withTimers(async timers => {
    let finish;
    const snapshots = [];
    const stop = watchRestartPreparation(() => new Promise(resolve => { finish = resolve; }), value => snapshots.push(value));
    stop();
    finish(response('compiling'));
    await settle();
    assert.deepEqual(snapshots, []);
    assert.equal(timers.size, 0);
  });
});

test('slow observations never overlap, and a lost observation retries', async () => {
  await withTimers(async (timers, tick) => {
    let finish;
    let fail;
    let reads = 0;
    const snapshots = [];
    const stop = watchRestartPreparation(() => {
      reads++;
      return new Promise((resolve, reject) => { finish = resolve; fail = reject; });
    }, value => snapshots.push(value));
    assert.equal(reads, 1);
    assert.equal(timers.size, 0);
    fail(new Error('temporary disconnection'));
    await settle();
    tick();
    assert.equal(reads, 2);
    assert.equal(timers.size, 0);
    finish(response('validating'));
    await settle();
    assert.equal(snapshots[0].phase, 'validating');
    stop();
    assert.equal(timers.size, 0);
  });
});

test('unknown and older phases cannot replace the last confirmed phase', async () => {
  await withTimers(async (_timers, tick) => {
    const values = [response('compiling', 10), response('invented', 11), response('checking', 9), response('frontend', 12)];
    const snapshots = [];
    const stop = watchRestartPreparation(async () => values.shift(), value => snapshots.push(value));
    await settle();
    for (let i = 0; i < 3; i++) { tick(); await settle(); }
    assert.deepEqual(snapshots.map(value => value.phase), ['compiling', 'frontend']);
    stop();
  });
});

test('automatic retry relays on the same bounded observer and keeps elapsed progress', async () => {
  await withTimers(async (timers, tick) => {
    let finish;
    let reads = 0;
    const snapshots = [];
    const stop = watchRestartPreparation(() => {
      reads++;
      return new Promise(resolve => { finish = resolve; });
    }, value => snapshots.push(value));
    for (const [index, phase] of ['compiling', 'retrying', 'checking', 'frontend'].entries()) {
      assert.equal(reads, index + 1);
      assert.equal(timers.size, 0, 'only one observation may be in flight');
      finish({ record: { status: 'approved', preparation: {
        phase, updatedAt: 10 + index, elapsedSeconds: 20 + index * 10,
      } } });
      await settle();
      assert.equal(timers.size, 1);
      if (index < 3) tick();
    }
    assert.deepEqual(snapshots.map(value => value.phase), ['compiling', 'retrying', 'checking', 'frontend']);
    assert.deepEqual(snapshots.map(value => value.elapsedSeconds), [20, 30, 40, 50]);
    stop();
    assert.equal(timers.size, 0);
  });
});

test('every shipped locale explains each preparation phase and its hint', () => {
  const schema = require('../contracts/restart_preparation_v1.json');
  const localesDir = path.resolve(__dirname, '../frontend/src/i18n/locales');
  for (const file of fs.readdirSync(localesDir).filter(name => name.endsWith('.json'))) {
    const locale = JSON.parse(fs.readFileSync(path.join(localesDir, file), 'utf8'));
    for (const phase of schema.properties.phase.enum) {
      for (const suffix of ['', 'Hint']) {
        const key = `update.preparation.${phase}${suffix}`;
        assert.equal(typeof locale[key], 'string', `${file}: missing ${key}`);
        assert.ok(locale[key].trim(), `${file}: empty ${key}`);
      }
    }
  }
});

test('health polling surfaces deferred manager preparation and advances to bind on outage', async () => {
  const file = path.resolve(__dirname, '../frontend/src/runtime/sections/update.js');
  const source = ts.createSourceFile(file, fs.readFileSync(file, 'utf8'), ts.ScriptTarget.Latest);
  const extract = name => {
    const node = source.statements.find(s => ts.isFunctionDeclaration(s) && s.name?.text === name);
    assert.ok(node, `missing ${name}`);
    return node.getText(source);
  };
  const elements = new Map([
    ['updRestartTitle', { textContent: '' }],
    ['updRestartSub', { textContent: '' }],
    ['updRestartPhase', { textContent: '' }],
    ['updRestartFill', { style: {} }],
    ['updRestartPct', { textContent: '' }],
    ['updRestartBar', { setAttribute() {}, removeAttribute() {} }],
    ['updRestartCard', { classList: { remove() {} } }],
  ]);
  const diagnostics = [];
  let healthAnswer = { ok: true, bootId: 'old-boot', boot: { status: 'ready' } };
  let approvalAnswer = { record: { preparation: { phase: 'frontend', elapsedSeconds: 18, updatedAt: 100 } } };
  const phaseLabelCalls = [];
  const ctx = {
    Date, Math, Number, String, Set,
    _RESTART_PREPARATION_PHASES: new Set(require('../contracts/restart_preparation_v1.json').properties.phase.enum),
    _RESTART_SLOW_AFTER_S: 180,
    _restartDone: false,
    _restartAcceptedAt: 1000,
    _restartT0: 1000,
    _restartBootingAt: 0,
    _restartLastPct: 0,
    _restartHealthProbeActive: false,
    _restartAttemptGeneration: 1,
    _restartOutcomeApprovalId: 'appr-1',
    _restartPreBootId: 'old-boot',
    _restartObservedBoot: null,
    _restartPreBootProfile: null,
    _restartUnreachableSince: 0,
    _restartPreparationSnapshot: null,
    _restartManagerProgress: null,
    _restartManagerLastEventAt: 0,
    _restartManagerLastUpdatedAt: 0,
    _restartNotice: '',
    parseRestartManagerProgress: record => (record && record.restartProgress) || null,
    restartManagerStageProgress: p => (p ? { pct: 35, key: p.stage, label: p.stageLabel || '', detail: p.detail || '' } : null),
    document: { getElementById: id => elements.get(id) || null },
    Api: {
      health: { info: async () => { if (healthAnswer instanceof Error) throw healthAnswer; return healthAnswer; } },
      update: { getLifecycleApproval: async () => approvalAnswer },
    },
    projectRestartHealth: (info, pre) => {
      if (!info) return { kind: 'unavailable' };
      if (pre && info.bootId === pre) return { kind: 'old' };
      return { kind: 'ready', info };
    },
    restartPhaseLabel: (key, serverLabel, translate) => {
      phaseLabelCalls.push({ key, serverLabel, hasTranslate: typeof translate === 'function' });
      return serverLabel || translate(`update.phase.${key}`);
    },
    restartWaitNotice: () => null,
    recordRestartDiagnostic: (_card, line) => diagnostics.push(line),
    _restartCardSelectionActive: () => false,
    _setRestartText: (el, text) => { el.textContent = text; },
    _restartBeginCutover: () => {},
    _restartFailBeforeStart: () => { throw new Error('unexpected failure'); },
    _restartFailBoot: () => { throw new Error('unexpected boot failure'); },
    _restartSucceed: () => { throw new Error('unexpected early success'); },
    _restartShowNotice: () => {},
    t: key => `T:${key}`,
  };
  runInNewContext(
    `${extract('_restartClearNotice')}\n${extract('_restartApplyManagerProgress')}\n${extract('_restartApplyPreparationSnapshot')}\n${extract('_paintRestartProgress')}\n${extract('_restartCheckHealth')}`,
    ctx,
  );
  // 1. Old server still answers while manager runs frontend preparation.
  await ctx._restartCheckHealth();
  assert.equal(elements.get('updRestartTitle').textContent, 'T:update.preparation.frontend');
  assert.equal(elements.get('updRestartSub').textContent, 'T:update.preparation.frontendHint');
  assert.equal(ctx._restartBootingAt, 0);
  ctx._paintRestartProgress({ pct: 15, key: 'shutdown' }, 18);
  assert.ok(elements.get('updRestartPhase').textContent.startsWith('T:update.preparation.frontend'));
  assert.ok(diagnostics.some(line => line.includes('preparation=frontend')));

  // 2. When live restartProgress arrives alongside preparation, live stage label wins.
  approvalAnswer = {
    record: {
      preparation: { phase: 'compiling', elapsedSeconds: 30, updatedAt: 110 },
      restartProgress: {
        outcome: 'started',
        stage: 'building_server',
        stageIndex: 2,
        stageTotal: 9,
        stageLabel: 'Building server and execution engine',
        detail: 'Compiling tofu-server',
        updatedAt: 110,
      },
    },
  };
  await ctx._restartCheckHealth();
  ctx._paintRestartProgress({ pct: 25, key: 'building_server', label: 'Building server and execution engine' }, 30);
  assert.ok(
    elements.get('updRestartPhase').textContent.startsWith('Building server and execution engine'),
    `expected live manager stage label, got ${elements.get('updRestartPhase').textContent}`,
  );

  // 3. Old server stops; port becomes unreachable -> clears preparation, logs cutover, starts bind timeline.
  healthAnswer = new Error('Failed to fetch');
  await ctx._restartCheckHealth();
  assert.equal(ctx._restartPreparationSnapshot, null);
  assert.ok(ctx._restartBootingAt > 0, 'first unavailable probe must start bind timeline');
  assert.ok(
    diagnostics.some(line => line.includes('old process stopped')),
    `expected old-process-stopped diagnostic, got ${JSON.stringify(diagnostics)}`,
  );
  assert.equal(elements.get('updRestartTitle').textContent, 'T:update.restartTitle');
  ctx._paintRestartProgress({ pct: 22, key: 'bind' }, 95);
  assert.ok(phaseLabelCalls.some(call => call.key === 'bind' && call.hasTranslate));
});

test('cancelling force-confirm preparation re-opens updateModal and restartServer is eagerly bridged', () => {
  const updatePath = path.resolve(__dirname, '../frontend/src/runtime/sections/update.js');
  const source = ts.createSourceFile(updatePath, fs.readFileSync(updatePath, 'utf8'), ts.ScriptTarget.Latest);
  const cancelFn = source.statements.find(s => ts.isFunctionDeclaration(s) && s.name?.text === '_restartCancelPreparation');
  assert.ok(cancelFn);
  let dockRemoved = false;
  let modalOpen = false;
  let rendered = false;
  const ctx = {
    _restartDone: false,
    _restartActive: true,
    _updateDoneResult: null,
    _updateState: { up_to_date: true },
    _restartStopTimers: () => {},
    _restartEndAvailabilityScope: () => {},
    _restartSetControlsBusy: () => {},
    _renderUpdateDialogBody: () => { rendered = true; },
    document: {
      getElementById: id => {
        if (id === 'restart-progress-dock') return { remove: () => { dockRemoved = true; } };
        if (id === 'updateModal') return { classList: { add: cls => { if (cls === 'open') modalOpen = true; } } };
        return null;
      },
    },
  };
  runInNewContext(`(${cancelFn.getText(source)})()`, ctx);
  assert.equal(dockRemoved, true);
  assert.equal(rendered, true);
  assert.equal(modalOpen, true);

  const bridgeSrc = fs.readFileSync(
    path.resolve(__dirname, '../frontend/src/runtime/sections/feature-bridge.js'),
    'utf8',
  );
  const appSrc = fs.readFileSync(
    path.resolve(__dirname, '../frontend/src/application.ts'),
    'utf8',
  );
  for (const entry of ['restartServer', 'shutdownServer']) {
    assert.ok(bridgeSrc.includes(`'${entry}'`), `feature-bridge.js must stub ${entry}`);
    assert.ok(appSrc.includes(`'${entry}'`), `application.ts must route ${entry}`);
  }
});
