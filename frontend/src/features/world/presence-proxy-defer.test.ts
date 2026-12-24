// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import proxySource from '../../runtime/sections/presence_proxy.js?raw';
import presenceSource from '../../runtime/sections/presence.js?raw';
import bgProxySource from '../../runtime/sections/background_activity_proxy.js?raw';
import coreSource from '../../runtime/sections/core.js?raw';
import projectStateSource from '../../runtime/sections/project_state.js?raw';
import conversationTurnStoreSource from '../../runtime/sections/main/conversation_turn_store.js?raw';
import { createSameTaskReadJoin } from '../project-coordination-read-join';

interface ProgressObservation {
  projectPath: string;
  conversationId: string;
  bindingRevision: number;
  revision: number;
}

interface ProxyScope {
  __presenceWired?: boolean;
  _loadPresenceRuntime?: () => Promise<void>;
  _worldHidesClassicChrome?: () => boolean;
  presenceRefresh?: (options?: { withoutGroups?: boolean }) => void;
  flushDeferredPresence?: () => void;
  observeCoordinatorProgress?: (progress: ProgressObservation) => void;
  recoverProjectCoordination?: () => void;
  ensureRouterWatchdogConversation?: () => Promise<unknown>;
  flushDeferredVoice?: () => void;
  flushDeferredBusyWakes?: () => void;
  ensureBackgroundActivityRuntime?: () => void;
}

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(turns = 6) {
  for (let i = 0; i < turns; i += 1) {
    await Promise.resolve();
  }
}

function mountProxy(options: {
  initialHidden: boolean;
  loader?: () => Promise<void>;
}) {
  let hidden = options.initialHidden;
  const observed: ProgressObservation[] = [];
  let recoverCount = 0;
  const scope: ProxyScope = {
    _worldHidesClassicChrome: () => hidden,
    _loadPresenceRuntime: options.loader ?? vi.fn(async () => {
      scope.__presenceWired = true;
      scope.observeCoordinatorProgress = (progress) => { observed.push(progress); };
      scope.recoverProjectCoordination = () => { recoverCount += 1; };
      scope.flushDeferredPresence = () => {};
    }),
  };
  new Function('runtimeScope', '_worldHidesClassicChrome', proxySource)(scope, () => hidden);
  return {
    scope,
    observed,
    get recoverCount() { return recoverCount; },
    setHidden(next: boolean) { hidden = next; },
  };
}

interface MockSurface {
  mode: 'canvas' | 'sidebar';
  refresh: ReturnType<typeof vi.fn>;
  recover: ReturnType<typeof vi.fn>;
  observeProgress: ReturnType<typeof vi.fn>;
  destroy: ReturnType<typeof vi.fn>;
  coordinatorId: ReturnType<typeof vi.fn>;
  scope: () => { binding: (path: string, signal?: AbortSignal) => Promise<unknown> } | null;
}

function mountPresence(options?: {
  scope?: ProxyScope;
  useRealJoinRead?: boolean;
  onRefresh?: (surface: MockSurface) => void;
}) {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const scope: ProxyScope = options?.scope ?? {};
  const surfaces: MockSurface[] = [];
  const beginEpoch = vi.fn();
  const realJoin = createSameTaskReadJoin();
  const joinFactory = () => {
    if (options?.useRealJoinRead) {
      const wrapped = ((...args: Parameters<typeof realJoin>) => realJoin(...args)) as typeof realJoin;
      wrapped.beginEpoch = () => {
        beginEpoch();
        realJoin.beginEpoch();
      };
      return wrapped;
    }
    const fn = vi.fn(async () => null) as unknown as typeof realJoin;
    fn.beginEpoch = beginEpoch;
    return fn;
  };
  const globalRouter = {
    refresh: vi.fn(),
    recover: vi.fn(),
    destroy: vi.fn(),
    home: () => '',
    conversationId: () => '',
  };
  const routerWatchdog = {
    refresh: vi.fn(),
    reload: vi.fn(),
    ensure: vi.fn(),
    destroy: vi.fn(),
    location: () => '',
    conversationId: () => '',
    settings: document.createElement('div'),
  };
  const groupRefresh = vi.fn();
  const groupDestroy = vi.fn();
  const bindingSignals: AbortSignal[] = [];
  const createSurface = (ports: { mode: 'canvas' | 'sidebar'; scope: MockSurface['scope'] }) => {
    const entry: MockSurface = {
      mode: ports.mode,
      refresh: vi.fn(() => { options?.onRefresh?.(entry); }),
      recover: vi.fn(),
      observeProgress: vi.fn(),
      destroy: vi.fn(),
      coordinatorId: vi.fn(() => ''),
      scope: ports.scope,
    };
    surfaces.push(entry);
    return entry;
  };
  new Function(
    'runtimeScope',
    'pushSubscribe',
    'pushUnsubscribe',
    'createProjectCoordinationSurface',
    'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace',
    'getActiveConv',
    'Api',
    'getFolders',
    'getActiveFolderId',
    'loadConversation',
    '_projectConversationNavigation',
    'createGlobalRouterEntry',
    'createRouterWatchdogEntry',
    'createCoordinatorConversationGroups',
    'const conversations = [];\n'
      + 'const mergeConversationCatalogRows = () => 0;\n'
      + 'const renderConversationList = () => {};\n'
      + 'const t = (key) => key;\n'
      + 'const escapeHtml = (value) => String(value ?? "");\n'
      + 'const entityRecordValues = (record) => Object.values(record || {});\n'
      + 'const coordinatorWorkerStatus = () => "idle";\n'
      + presenceSource,
  )(
    scope,
    vi.fn(),
    vi.fn(),
    createSurface,
    joinFactory,
    vi.fn(),
    () => ({ id: 'conv-1', projectPath: '/proj-a' }),
    {
      project: {
        coordination: vi.fn((_path: string, signal: AbortSignal) => {
          bindingSignals.push(signal);
          return new Promise(() => {});
        }),
      },
    },
    () => [{ id: 'folder-a', projectPaths: ['/proj-a'] }],
    () => 'folder-a',
    vi.fn(),
    { checkpoint: () => () => true, prepareDraft: () => false },
    () => globalRouter,
    () => routerWatchdog,
    () => ({ refresh: groupRefresh, refreshActive: vi.fn(), destroy: groupDestroy }),
  );
  const canvasSurface = surfaces.find((item) => item.mode === 'canvas')!;
  const sidebarSurface = surfaces.find((item) => item.mode === 'sidebar')!;
  return {
    scope,
    canvasSurface,
    sidebarSurface,
    globalRouter,
    routerWatchdog,
    groupRefresh,
    beginEpoch,
    bindingSignals,
  };
}

function progress(overrides: Partial<ProgressObservation> = {}): ProgressObservation {
  return {
    projectPath: '/proj-a',
    conversationId: 'coord-a',
    bindingRevision: 1,
    revision: 1,
    ...overrides,
  };
}

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.innerHTML = '';
  delete document.body.dataset.workspace;
  delete document.body.dataset.conversationDock;
  vi.restoreAllMocks();
});

describe('presence_proxy.js world chrome deferral', () => {
  it('defers bundle load while hidden and replays coalesced progress and recovery once on flush', async () => {
    const loadGate = deferred<void>();
    const observed: ProgressObservation[] = [];
    let recoverCount = 0;
    const loader = vi.fn(async () => {
      await loadGate.promise;
      proxy.scope.__presenceWired = true;
      proxy.scope.observeCoordinatorProgress = (item) => { observed.push(item); };
      proxy.scope.recoverProjectCoordination = () => { recoverCount += 1; };
      proxy.scope.flushDeferredPresence = () => {};
    });
    const proxy = mountProxy({ initialHidden: true, loader });

    const pRev1 = progress({ revision: 1 });
    const pRev3 = progress({ projectPath: '/proj-a/', revision: 3 });
    const pRev2Stale = progress({ revision: 2 });
    const pOther = progress({ projectPath: '/proj-b', conversationId: 'coord-b', revision: 1 });

    proxy.scope.observeCoordinatorProgress!(pRev1);
    proxy.scope.observeCoordinatorProgress!(pRev3);
    proxy.scope.observeCoordinatorProgress!(pRev2Stale);
    proxy.scope.observeCoordinatorProgress!(pOther);
    proxy.scope.recoverProjectCoordination!();
    proxy.scope.recoverProjectCoordination!();
    await flushMicrotasks();

    expect(loader).not.toHaveBeenCalled();

    // Flushing while still hidden must keep the bundle idle and preserve pending state.
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();
    expect(loader).not.toHaveBeenCalled();

    // Simulate leaving #/world: application.ts calls flush synchronously and world.ts again in a microtask.
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();
    expect(loader).toHaveBeenCalledTimes(1);
    expect(observed).toEqual([]);
    expect(recoverCount).toBe(0);

    loadGate.resolve();
    await flushMicrotasks();

    expect(observed).toEqual([pRev3, pOther]);
    expect(recoverCount).toBe(1);

    // Subsequent flush does not replay again.
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();
    expect(observed).toEqual([pRev3, pOther]);
    expect(recoverCount).toBe(1);
  });

  it('retains in-flight progress and recovery received while the dynamic import is resolving', async () => {
    const loadGate = deferred<void>();
    const observed: ProgressObservation[] = [];
    let recoverCount = 0;
    const loader = vi.fn(async () => {
      await loadGate.promise;
      proxy.scope.__presenceWired = true;
      proxy.scope.observeCoordinatorProgress = (item) => { observed.push(item); };
      proxy.scope.recoverProjectCoordination = () => { recoverCount += 1; };
      proxy.scope.flushDeferredPresence = () => {};
    });
    const proxy = mountProxy({ initialHidden: true, loader });

    proxy.scope.observeCoordinatorProgress!(progress({ revision: 1 }));
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();
    expect(loader).toHaveBeenCalledTimes(1);

    const pRev4 = progress({ revision: 4 });
    const pRebound = progress({ bindingRevision: 2, revision: 1 });
    proxy.scope.observeCoordinatorProgress!(pRev4);
    proxy.scope.observeCoordinatorProgress!(pRebound);
    proxy.scope.recoverProjectCoordination!();

    loadGate.resolve();
    await flushMicrotasks();

    expect(loader).toHaveBeenCalledTimes(1);
    expect(observed).toEqual([pRev4, pRebound]);
    expect(recoverCount).toBe(1);
  });

  it('fires immediately when classic chrome is visible (classic chat or docked chat)', async () => {
    const proxy = mountProxy({ initialHidden: false });
    const loader = proxy.scope._loadPresenceRuntime as ReturnType<typeof vi.fn>;
    const p = progress({ revision: 2 });

    proxy.scope.observeCoordinatorProgress!(p);
    proxy.scope.recoverProjectCoordination!();
    await flushMicrotasks();

    expect(loader).toHaveBeenCalledTimes(1);
    expect(proxy.observed).toEqual([p]);
    expect(proxy.recoverCount).toBe(1);
  });

  it('preserves pending progress and recovery across a failed load so the next flush retries cleanly', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const observed: ProgressObservation[] = [];
    let recoverCount = 0;
    let attempt = 0;
    const loader = vi.fn(async () => {
      attempt += 1;
      if (attempt === 1) throw new Error('chunk fetch failed');
      proxy.scope.__presenceWired = true;
      proxy.scope.observeCoordinatorProgress = (item) => { observed.push(item); };
      proxy.scope.recoverProjectCoordination = () => { recoverCount += 1; };
      proxy.scope.flushDeferredPresence = () => {};
    });
    const proxy = mountProxy({ initialHidden: true, loader });
    const p = progress({ revision: 5 });

    proxy.scope.observeCoordinatorProgress!(p);
    proxy.scope.recoverProjectCoordination!();
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();

    expect(loader).toHaveBeenCalledTimes(1);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(observed).toEqual([]);
    expect(recoverCount).toBe(0);

    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();

    expect(loader).toHaveBeenCalledTimes(2);
    expect(observed).toEqual([p]);
    expect(recoverCount).toBe(1);
  });

  it('hands off deferred state to real presence.js if hidden again before load resolves', async () => {
    const loadGate = deferred<void>();
    let mounted!: ReturnType<typeof mountPresence>;
    const loader = vi.fn(async () => {
      await loadGate.promise;
      mounted = mountPresence({ scope: proxy.scope });
    });
    const proxy = mountProxy({ initialHidden: true, loader });
    const p = progress({ revision: 6 });

    proxy.scope.observeCoordinatorProgress!(p);
    proxy.scope.recoverProjectCoordination!();
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();

    // User returns to #/world before the chunk finishes loading.
    proxy.setHidden(true);
    loadGate.resolve();
    await flushMicrotasks();

    expect(mounted.canvasSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.sidebarSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.recover).not.toHaveBeenCalled();
    expect(mounted.sidebarSurface.recover).not.toHaveBeenCalled();
    expect(mounted.globalRouter.recover).not.toHaveBeenCalled();
    expect(mounted.beginEpoch).not.toHaveBeenCalled();

    // Opening docked chat flushes the handed-off state inside presence.js.
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();

    expect(mounted.beginEpoch).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.refresh).toHaveBeenCalledTimes(1);
    expect(mounted.sidebarSurface.refresh).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.observeProgress).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.observeProgress).toHaveBeenCalledWith(p);
    expect(mounted.sidebarSurface.observeProgress).toHaveBeenCalledTimes(1);
    expect(mounted.sidebarSurface.observeProgress).toHaveBeenCalledWith(p);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.sidebarSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.globalRouter.recover).toHaveBeenCalledTimes(1);
  });

  it('does not recurse when presence marks __presenceWired without replacing proxy hooks', async () => {
    let hookReads = 0;
    const rawScope: ProxyScope = {
      _loadPresenceRuntime: vi.fn(async () => {
        rawScope.__presenceWired = true;
      }),
    };
    const guardedScope = new Proxy(rawScope, {
      get(target, prop, receiver) {
        if ((prop === 'observeCoordinatorProgress' || prop === 'recoverProjectCoordination') && ++hookReads > 10) {
          throw new Error(`infinite proxy recursion on ${String(prop)}`);
        }
        return Reflect.get(target, prop, receiver);
      },
    });
    new Function('runtimeScope', '_worldHidesClassicChrome', proxySource)(guardedScope, () => false);

    guardedScope.observeCoordinatorProgress!(progress({ revision: 1 }));
    guardedScope.recoverProjectCoordination!();
    await flushMicrotasks();

    expect(rawScope._loadPresenceRuntime).toHaveBeenCalledTimes(1);
    expect(hookReads).toBeLessThanOrEqual(10);
  });

  it('defers draining proxy observe/recover when load resolves while hidden and drains once on visible flush', async () => {
    const loadGate = deferred<void>();
    const observe = vi.fn<(item: ProgressObservation) => void>();
    const recover = vi.fn<() => void>();
    const wiredFlush = vi.fn<() => void>();
    const loader = vi.fn(async () => {
      await loadGate.promise;
      proxy.scope.__presenceWired = true;
      proxy.scope.observeCoordinatorProgress = observe;
      proxy.scope.recoverProjectCoordination = recover;
      proxy.scope.flushDeferredPresence = wiredFlush;
    });
    const proxy = mountProxy({ initialHidden: true, loader });
    const p1 = progress({ revision: 2 });
    const p2 = progress({ projectPath: '/proj-b', conversationId: 'coord-b', revision: 1 });

    proxy.scope.observeCoordinatorProgress!(p1);
    proxy.scope.observeCoordinatorProgress!(p2);
    proxy.scope.recoverProjectCoordination!();
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();

    proxy.setHidden(true);
    loadGate.resolve();
    await flushMicrotasks();

    expect(observe).not.toHaveBeenCalled();
    expect(recover).not.toHaveBeenCalled();

    // Still hidden: flush stays a no-op and preserves pending state.
    proxy.scope.flushDeferredPresence!();
    expect(observe).not.toHaveBeenCalled();
    expect(recover).not.toHaveBeenCalled();

    // Returning to visible chrome drains once and delegates to the wired flush.
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    expect(observe.mock.calls).toEqual([[p1], [p2]]);
    expect(recover).toHaveBeenCalledTimes(1);
    expect(wiredFlush).toHaveBeenCalledTimes(1);

    // Subsequent flush does not replay proxy state again.
    proxy.scope.flushDeferredPresence!();
    expect(observe).toHaveBeenCalledTimes(2);
    expect(recover).toHaveBeenCalledTimes(1);
    expect(wiredFlush).toHaveBeenCalledTimes(2);
  });

  it('defers draining when load resolves while hidden without replacing flushDeferredPresence', async () => {
    const loadGate = deferred<void>();
    const observe = vi.fn<(item: ProgressObservation) => void>();
    const recover = vi.fn<() => void>();
    const loader = vi.fn(async () => {
      await loadGate.promise;
      proxy.scope.__presenceWired = true;
      proxy.scope.observeCoordinatorProgress = observe;
      proxy.scope.recoverProjectCoordination = recover;
    });
    const proxy = mountProxy({ initialHidden: true, loader });
    const p = progress({ revision: 4 });

    proxy.scope.observeCoordinatorProgress!(p);
    proxy.scope.recoverProjectCoordination!();
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();

    proxy.setHidden(true);
    loadGate.resolve();
    await flushMicrotasks();
    expect(observe).not.toHaveBeenCalled();
    expect(recover).not.toHaveBeenCalled();

    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();
    expect(observe.mock.calls).toEqual([[p]]);
    expect(recover).toHaveBeenCalledTimes(1);
  });

  it('does not invoke wired presence.js hooks while hidden and coalesces with newer post-load progress on flush', async () => {
    const loadGate = deferred<void>();
    let mounted!: ReturnType<typeof mountPresence>;
    let observeSpy!: ReturnType<typeof vi.fn<(item: ProgressObservation) => void>>;
    let recoverSpy!: ReturnType<typeof vi.fn<() => void>>;
    const loader = vi.fn(async () => {
      await loadGate.promise;
      mounted = mountPresence({ scope: proxy.scope });
      const realObserve = proxy.scope.observeCoordinatorProgress!;
      const realRecover = proxy.scope.recoverProjectCoordination!;
      observeSpy = vi.fn((item: ProgressObservation) => realObserve(item));
      recoverSpy = vi.fn(() => realRecover());
      proxy.scope.observeCoordinatorProgress = observeSpy;
      proxy.scope.recoverProjectCoordination = recoverSpy;
    });
    const proxy = mountProxy({ initialHidden: true, loader });
    const pStale = progress({ revision: 1 });
    const pNewer = progress({ revision: 7 });

    proxy.scope.observeCoordinatorProgress!(pStale);
    proxy.scope.recoverProjectCoordination!();
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();
    await flushMicrotasks();

    proxy.setHidden(true);
    loadGate.resolve();
    await flushMicrotasks();

    expect(observeSpy).not.toHaveBeenCalled();
    expect(recoverSpy).not.toHaveBeenCalled();
    expect(mounted.beginEpoch).not.toHaveBeenCalled();

    // Newer progress arrives directly in wired presence.js while still hidden.
    proxy.scope.observeCoordinatorProgress!(pNewer);
    proxy.setHidden(false);
    proxy.scope.flushDeferredPresence!();

    expect(mounted.beginEpoch).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.observeProgress.mock.calls).toEqual([[pNewer]]);
    expect(mounted.sidebarSurface.observeProgress.mock.calls).toEqual([[pNewer]]);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.sidebarSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.globalRouter.recover).toHaveBeenCalledTimes(1);
  });
});

describe('presence.js world chrome deferral', () => {
  it('defers observeCoordinatorProgress and recoverProjectCoordination in #/world and flushes on docked chat', () => {
    document.body.dataset.workspace = 'chat';
    const mounted = mountPresence();
    mounted.canvasSurface.refresh.mockClear();
    mounted.sidebarSurface.refresh.mockClear();
    mounted.groupRefresh.mockClear();
    mounted.beginEpoch.mockClear();

    // Enter #/world without docked chat.
    document.body.dataset.workspace = 'world';
    document.body.dataset.conversationDock = 'closed';

    const pRev2 = progress({ revision: 2 });
    const pRev1Stale = progress({ revision: 1 });
    const pOther = progress({ projectPath: '/proj-b', conversationId: 'coord-b', revision: 4 });
    mounted.scope.observeCoordinatorProgress!(pRev2);
    mounted.scope.observeCoordinatorProgress!(pRev1Stale);
    mounted.scope.observeCoordinatorProgress!(pOther);
    mounted.scope.recoverProjectCoordination!();
    mounted.scope.recoverProjectCoordination!();

    expect(mounted.beginEpoch).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.sidebarSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.recover).not.toHaveBeenCalled();
    expect(mounted.sidebarSurface.recover).not.toHaveBeenCalled();
    expect(mounted.globalRouter.recover).not.toHaveBeenCalled();

    // Flush while still hidden must remain a no-op and retain deferred work.
    mounted.scope.flushDeferredPresence!();
    expect(mounted.canvasSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.recover).not.toHaveBeenCalled();

    // Open docked chat inside #/world: classic chrome is now visible.
    document.body.dataset.conversationDock = 'chat';
    mounted.scope.flushDeferredPresence!();

    expect(mounted.beginEpoch).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.refresh).not.toHaveBeenCalled();
    expect(mounted.sidebarSurface.refresh).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.observeProgress.mock.calls).toEqual([[pRev2], [pOther]]);
    expect(mounted.sidebarSurface.observeProgress.mock.calls).toEqual([[pRev2], [pOther]]);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.sidebarSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.globalRouter.recover).toHaveBeenCalledTimes(1);

    // Second flush is a no-op.
    mounted.scope.flushDeferredPresence!();
    expect(mounted.beginEpoch).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.observeProgress).toHaveBeenCalledTimes(2);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(1);

    // While docked chat stays open, new updates fire immediately.
    const pLive = progress({ revision: 5 });
    mounted.scope.observeCoordinatorProgress!(pLive);
    mounted.scope.recoverProjectCoordination!();
    expect(mounted.canvasSurface.observeProgress).toHaveBeenLastCalledWith(pLive);
    expect(mounted.sidebarSurface.observeProgress).toHaveBeenLastCalledWith(pLive);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(2);
    expect(mounted.sidebarSurface.recover).toHaveBeenCalledTimes(2);
    expect(mounted.globalRouter.recover).toHaveBeenCalledTimes(2);
  });

  it('resets the project read epoch once before refreshing so flush does not abort its own reads', () => {
    document.body.dataset.workspace = 'world';
    const mounted = mountPresence({
      useRealJoinRead: true,
      onRefresh: (surface) => {
        if (surface.mode === 'canvas') {
          void surface.scope()?.binding('/proj-a', new AbortController().signal).catch(() => {});
        }
      },
    });
    expect(mounted.bindingSignals).toHaveLength(0);

    mounted.scope.observeCoordinatorProgress!(progress({ revision: 3 }));
    mounted.scope.recoverProjectCoordination!();
    expect(mounted.beginEpoch).not.toHaveBeenCalled();

    document.body.dataset.workspace = 'chat';
    mounted.scope.flushDeferredPresence!();

    expect(mounted.beginEpoch).toHaveBeenCalledTimes(1);
    expect(mounted.bindingSignals).toHaveLength(1);
    expect(mounted.bindingSignals[0].aborted).toBe(false);
    expect(mounted.canvasSurface.observeProgress).toHaveBeenCalledTimes(1);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(1);
    expect(mounted.globalRouter.recover).toHaveBeenCalledTimes(1);
  });

  it('respects runtimeScope._worldHidesClassicChrome when present and fires immediately in classic chat', () => {
    let hidden = true;
    const mounted = mountPresence({
      scope: { _worldHidesClassicChrome: () => hidden },
    });

    const p1 = progress({ revision: 1 });
    mounted.scope.observeCoordinatorProgress!(p1);
    mounted.scope.recoverProjectCoordination!();
    expect(mounted.canvasSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.recover).not.toHaveBeenCalled();

    hidden = false;
    mounted.scope.flushDeferredPresence!();
    expect(mounted.canvasSurface.observeProgress).toHaveBeenCalledWith(p1);
    expect(mounted.canvasSurface.recover).toHaveBeenCalledTimes(1);

    const p2 = progress({ revision: 2 });
    mounted.scope.observeCoordinatorProgress!(p2);
    expect(mounted.canvasSurface.observeProgress).toHaveBeenLastCalledWith(p2);
  });

  it('drops deferred progress and recovery on non-persisted pagehide', () => {
    document.body.dataset.workspace = 'world';
    const mounted = mountPresence();
    mounted.scope.observeCoordinatorProgress!(progress({ revision: 2 }));
    mounted.scope.recoverProjectCoordination!();

    window.dispatchEvent(new Event('pagehide'));
    document.body.dataset.workspace = 'chat';
    mounted.scope.flushDeferredPresence!();

    expect(mounted.canvasSurface.observeProgress).not.toHaveBeenCalled();
    expect(mounted.canvasSurface.recover).not.toHaveBeenCalled();
    expect(mounted.globalRouter.recover).not.toHaveBeenCalled();
  });

  it('coalesces bursty project push frames in the same microtask turn into one epoch advance and one group revalidation', async () => {
    const pushHandlers: Array<(frame: Record<string, unknown>) => void> = [];
    const groupRevalidate = vi.fn();
    document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
    const scope: ProxyScope & { coordinatorConversationGroups?: { revalidate?: ReturnType<typeof vi.fn> } } = {};
    const beginEpoch = vi.fn();
    let capturedScope: (() => { subscribe: (fn: (reason: string) => void) => () => void } | null) | null = null;
    const joinFactory = () => {
      const fn = vi.fn(async () => null) as unknown as ReturnType<typeof createSameTaskReadJoin>;
      fn.beginEpoch = beginEpoch;
      return fn;
    };
    new Function(
      'runtimeScope',
      'pushSubscribe',
      'pushUnsubscribe',
      'createProjectCoordinationSurface',
      'createSameTaskReadJoin',
      'openProjectCoordinationWorkspace',
      'getActiveConv',
      'Api',
      'getFolders',
      'getActiveFolderId',
      'loadConversation',
      '_projectConversationNavigation',
      'createGlobalRouterEntry',
      'createRouterWatchdogEntry',
      'createCoordinatorConversationGroups',
      'const conversations = [];\n'
        + 'const mergeConversationCatalogRows = () => 0;\n'
        + 'const renderConversationList = () => {};\n'
        + 'const t = (key) => key;\n'
        + 'const escapeHtml = (value) => String(value ?? "");\n'
        + 'const entityRecordValues = (record) => Object.values(record || {});\n'
        + presenceSource,
    )(
      scope,
      (channel: string, _task: string, handler: (frame: Record<string, unknown>) => void) => {
        if (channel === 'project') pushHandlers.push(handler);
        return () => {};
      },
      vi.fn(),
      (ports: { mode: string; scope: () => { subscribe: (fn: (reason: string) => void) => () => void } | null }) => {
        if (ports.mode === 'canvas') capturedScope = ports.scope;
        return {
          refresh: vi.fn(),
          recover: vi.fn(),
          observeProgress: vi.fn(),
          destroy: vi.fn(),
          coordinatorId: () => '',
        };
      },
      joinFactory,
      vi.fn(),
      () => ({ id: 'conv-1', projectPath: '/proj-a' }),
      { project: { coordination: vi.fn(async () => null) } },
      () => [{ id: 'folder-a', projectPaths: ['/proj-a'] }],
      () => 'folder-a',
      vi.fn(),
      { checkpoint: () => () => true, prepareDraft: () => false },
      () => ({ refresh: vi.fn(), recover: vi.fn(), destroy: vi.fn(), home: () => '', conversationId: () => '' }),
      () => ({ refresh: vi.fn(), reload: vi.fn(), ensure: vi.fn(), destroy: vi.fn(), location: () => '', conversationId: () => '', settings: document.createElement('div') }),
      () => ({ refresh: vi.fn(), refreshActive: vi.fn(), revalidate: groupRevalidate, destroy: vi.fn() }),
    );
    const listener = vi.fn();
    capturedScope!()!.subscribe(listener);
    beginEpoch.mockClear();
    groupRevalidate.mockClear();
    listener.mockClear();

    // 5 back-to-back project frames in one turn coalesce into 1 epoch advance, 1 listener call, and 1 revalidate.
    for (let i = 0; i < 5; i += 1) {
      pushHandlers.forEach((h) => h({
        projectKey: '/proj-a',
        kind: i === 2 ? 'coordinator_progress' : 'project_brain_changed',
      }));
    }
    expect(beginEpoch).toHaveBeenCalledTimes(1);
    expect(listener).toHaveBeenCalledTimes(1);
    expect(groupRevalidate).toHaveBeenCalledTimes(1);
    expect(groupRevalidate).toHaveBeenCalledWith({ force: true });

    // After the microtask drains, a frame in a subsequent turn starts a fresh epoch.
    await flushMicrotasks();
    pushHandlers.forEach((h) => h({ projectKey: '/proj-a', kind: 'project_brain_changed' }));
    expect(beginEpoch).toHaveBeenCalledTimes(2);
    expect(listener).toHaveBeenCalledTimes(2);
  });
});

interface BgProxyScope {
  _loadBackgroundActivityRuntime?: () => Promise<void>;
  _updateBackgroundActivityImpl?: (options?: { refresh?: boolean }) => void;
  ensureBackgroundActivityRuntime?: () => Promise<void>;
  updateBackgroundActivity?: (options?: { refresh?: boolean }) => void;
}

function mountBgProxy(options: { initialHidden: boolean; loader: () => Promise<void>; impl: ReturnType<typeof vi.fn> }) {
  let hidden = options.initialHidden;
  const scope: BgProxyScope = {
    _loadBackgroundActivityRuntime: async () => {
      await options.loader();
      scope._updateBackgroundActivityImpl = options.impl as (opts?: { refresh?: boolean }) => void;
    },
  };
  new Function('runtimeScope', '_worldHidesClassicChrome', bgProxySource)(scope, () => hidden);
  return {
    scope,
    setHidden(next: boolean) { hidden = next; },
  };
}

describe('background_activity_proxy.js world chrome deferral', () => {
  it('skips _updateBackgroundActivityImpl when load resolves while hidden and replays once on visible ensure', async () => {
    const loadGate = deferred<void>();
    const loader = vi.fn(() => loadGate.promise);
    const impl = vi.fn();
    const { scope, setHidden } = mountBgProxy({ initialHidden: false, loader, impl });

    scope.updateBackgroundActivity!({ refresh: true });
    expect(loader).toHaveBeenCalledTimes(1);

    setHidden(true);
    loadGate.resolve();
    await flushMicrotasks();
    expect(impl).not.toHaveBeenCalled();

    // Still hidden: ensure does not flush the deferred update.
    await scope.ensureBackgroundActivityRuntime!();
    expect(impl).not.toHaveBeenCalled();

    // Returning to visible chrome replays the deferred update once.
    setHidden(false);
    await scope.ensureBackgroundActivityRuntime!();
    expect(impl).toHaveBeenCalledTimes(1);
    expect(impl).toHaveBeenCalledWith({ refresh: true });

    await scope.ensureBackgroundActivityRuntime!();
    expect(impl).toHaveBeenCalledTimes(1);
  });

  it('defers loading when updateBackgroundActivity is called while hidden and loads on visible ensure', async () => {
    const loader = vi.fn(async () => {});
    const impl = vi.fn();
    const { scope, setHidden } = mountBgProxy({ initialHidden: true, loader, impl });

    scope.updateBackgroundActivity!({ refresh: false });
    scope.updateBackgroundActivity!({ refresh: true });
    await flushMicrotasks();
    expect(loader).not.toHaveBeenCalled();
    expect(impl).not.toHaveBeenCalled();

    setHidden(false);
    await scope.ensureBackgroundActivityRuntime!();
    await flushMicrotasks();
    expect(loader).toHaveBeenCalledTimes(1);
    expect(impl).toHaveBeenCalledTimes(1);
    expect(impl).toHaveBeenCalledWith({ refresh: true });
  });

  it('invokes _updateBackgroundActivityImpl immediately when load resolves while visible', async () => {
    const loader = vi.fn(async () => {});
    const impl = vi.fn();
    const { scope } = mountBgProxy({ initialHidden: false, loader, impl });

    scope.updateBackgroundActivity!({ refresh: false });
    expect(loader).not.toHaveBeenCalled();

    scope.updateBackgroundActivity!({ refresh: true });
    await flushMicrotasks();
    expect(loader).toHaveBeenCalledTimes(1);
    expect(impl).toHaveBeenCalledTimes(1);
    expect(impl).toHaveBeenCalledWith({ refresh: true });
  });
});

describe('core.js scrollToBottom button update deferral', () => {
  function mountCoreScroll(nearLatest: boolean) {
    document.body.innerHTML = '<button id="scrollToBottomBtn"></button>';
    const followLatest = vi.fn();
    const isNearLatest = vi.fn(() => nearLatest);
    const scope = {
      ConversationSurfacePresentation: { followLatest, isNearLatest },
    };
    const { scrollToBottom } = new Function(
      'runtimeScope',
      `${coreSource}\nreturn { scrollToBottom };`,
    )(scope) as { scrollToBottom: (force?: boolean) => void };
    const btn = document.getElementById('scrollToBottomBtn')!;
    return { scrollToBottom, followLatest, isNearLatest, btn };
  }

  it('defers and coalesces scroll button visibility reads to rAF when force is falsy', () => {
    const frames: FrameRequestCallback[] = [];
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb) => {
      frames.push(cb);
      return frames.length;
    });
    const { scrollToBottom, followLatest, isNearLatest, btn } = mountCoreScroll(false);

    scrollToBottom();
    scrollToBottom(false);

    expect(followLatest).toHaveBeenNthCalledWith(1, { force: false });
    expect(followLatest).toHaveBeenNthCalledWith(2, { force: false });
    expect(isNearLatest).not.toHaveBeenCalled();
    expect(btn.classList.contains('visible')).toBe(false);
    expect(frames).toHaveLength(1);

    frames[0](16);
    expect(isNearLatest).toHaveBeenCalledTimes(1);
    expect(isNearLatest).toHaveBeenCalledWith(120);
    expect(btn.classList.contains('visible')).toBe(true);
  });

  it('updates scroll button visibility synchronously when force is true', () => {
    const raf = vi.spyOn(window, 'requestAnimationFrame');
    const { scrollToBottom, followLatest, isNearLatest, btn } = mountCoreScroll(false);

    scrollToBottom(true);

    expect(followLatest).toHaveBeenCalledWith({ force: true });
    expect(isNearLatest).toHaveBeenCalledTimes(1);
    expect(isNearLatest).toHaveBeenCalledWith(120);
    expect(btn.classList.contains('visible')).toBe(true);
    expect(raf).not.toHaveBeenCalled();
  });
});

describe('application.ts world-return stale async guards', () => {
  const cleanups: Array<() => void> = [];

  afterEach(() => {
    while (cleanups.length > 0) cleanups.pop()!();
    vi.resetModules();
    vi.doUnmock('../../runtime/app-runtime.js');
    vi.doUnmock('../../i18n');
    vi.doUnmock('../../i18n/language-mirror');
    vi.doUnmock('../../ui');
    vi.doUnmock('../../api/transport');
    vi.doUnmock('../../surfaces/provenance');
    vi.doUnmock('../../application-shell/page-host');
    vi.doUnmock('../../core/feature-load-recovery');
    vi.doUnmock('../../core/page-wake-coordinator');
    vi.doUnmock('../../conversation/application/turn-intent');
    vi.doUnmock('../../boot-splash');
    vi.doUnmock('../../features/devices-pill');
    vi.doUnmock('../../surfaces/conversation-dock');
    vi.doUnmock('../../features/world');
    vi.doUnmock('../../features/paper');
    vi.doUnmock('../../features/background');
    localStorage.clear();
    window.location.hash = '';
  });

  async function bootApplicationHarness(options: {
    initialHash?: string;
    devicesPillLoader?: () => Promise<{ mountDevicesPill: () => void }>;
    convDockLoader?: () => Promise<{
      createRuntimeDockHostPorts: (...args: unknown[]) => unknown;
      mountConversationDock: (...args: unknown[]) => {
        refresh: () => { activityBadge: number; hasLiveWork: boolean };
        setOpen: (open: boolean) => void;
        isOpen: () => boolean;
        getModel: () => { activityBadge: number; hasLiveWork: boolean };
      };
    }>;
    turnIntentLoader?: () => Promise<Record<string, unknown>>;
  } = {}) {
    vi.resetModules();
    document.body.innerHTML =
      '<div id="convDock" hidden></div>' +
      '<div id="convDockBackdrop" hidden></div>' +
      '<button id="convDockToggleBtn" aria-expanded="false"></button>';
    window.location.hash = options.initialHash ?? '#/world';
    document.body.dataset.workspace = 'world';

    const origWinAdd = window.addEventListener.bind(window);
    const origDocAdd = document.addEventListener.bind(document);
    vi.spyOn(window, 'addEventListener').mockImplementation((...args: Parameters<typeof window.addEventListener>) => {
      origWinAdd(...args);
      cleanups.push(() => window.removeEventListener(...args));
    });
    vi.spyOn(document, 'addEventListener').mockImplementation((...args: Parameters<typeof document.addEventListener>) => {
      origDocAdd(...args);
      cleanups.push(() => document.removeEventListener(...args));
    });
    const prevIdle = (window as Window & { requestIdleCallback?: unknown }).requestIdleCallback;
    (window as Window & { requestIdleCallback?: unknown }).requestIdleCallback = vi.fn(() => 0);
    cleanups.push(() => {
      (window as Window & { requestIdleCallback?: unknown }).requestIdleCallback = prevIdle;
    });

    const services = new Map<string, unknown>();
    const ensureBg = vi.fn(async () => {});
    services.set('ensureBackgroundActivityRuntime', ensureBg);
    let navigateLoader!: (page: 'chat' | 'paper' | 'world' | 'devices' | 'knowledge') => Promise<void>;

    const actualPageHost = await vi.importActual<typeof import('../../application-shell/page-host')>(
      '../../application-shell/page-host',
    );
    const mountDevicesPill = vi.fn();
    let dockOpenState = false;
    const dockCtrl = {
      refresh: vi.fn(() => ({ activityBadge: 0, hasLiveWork: false })),
      setOpen: vi.fn((next: boolean) => { dockOpenState = next; }),
      isOpen: vi.fn(() => dockOpenState),
      getModel: vi.fn(() => ({ activityBadge: 2, hasLiveWork: true })),
    };
    const mountConversationDock = vi.fn(() => dockCtrl);

    vi.doMock('../../runtime/app-runtime.js', () => ({
      getRuntimeService: (name: string) => services.get(name),
      setRuntimeService: (name: string, value: unknown) => { services.set(name, value); },
      resolveRuntimeAction: () => undefined,
      runtimeReady: Promise.resolve(),
    }));
    vi.doMock('../../i18n', () => ({
      _i18nLang: 'en',
      _onLanguageChange: vi.fn(),
      ensureI18nDomains: vi.fn(async () => {}),
      t: (key: string) => key,
      UI_LANGUAGES: [{ code: 'en' }],
    }));
    vi.doMock('../../i18n/language-mirror', () => ({
      createLanguageMirror: () => ({
        initialize: vi.fn(),
        choose: vi.fn(),
        dispose: vi.fn(),
      }),
    }));
    vi.doMock('../../ui', () => ({
      installPageVisibilityAnimationGuard: vi.fn(),
      setUiTranslator: vi.fn(),
      toast: vi.fn(() => ({ el: document.createElement('div'), dismiss: vi.fn() })),
    }));
    vi.doMock('../../api/transport', () => ({
      ApiError: class extends Error { status = 500; },
      installLegacyApiBindings: vi.fn(),
      observeAuthExpired: vi.fn(),
      request: vi.fn(async () => ({})),
    }));
    vi.doMock('../../surfaces/provenance', () => ({ inspectSurfaceTree: () => ({}) }));
    vi.doMock('../../application-shell/page-host', () => ({
      workspacePath: actualPageHost.workspacePath,
      workspaceFromPath: actualPageHost.workspaceFromPath,
      goToWorkspace: vi.fn((path: string) => { window.location.hash = `/${path}`; }),
      showWorkspace: vi.fn((page: string) => { document.body.dataset.workspace = page; }),
      installWorkspaceNavigation: vi.fn((loader: typeof navigateLoader) => {
        navigateLoader = loader;
        return () => {};
      }),
    }));
    vi.doMock('../../core/feature-load-recovery', () => ({
      createFeatureLoadRecovery: () => ({
        offerRecovery: vi.fn(),
        consumePendingFeature: () => null,
      }),
      installFeatureLoadRecovery: vi.fn(),
    }));
    vi.doMock('../../core/page-wake-coordinator', () => ({
      getSharedPageWakeCoordinator: () => ({ subscribe: () => () => {} }),
    }));
    vi.doMock('../../conversation/application/turn-intent', async () => (
      options.turnIntentLoader ? options.turnIntentLoader() : {}
    ));
    vi.doMock('../../boot-splash', () => ({ startBootSplash: vi.fn() }));
    vi.doMock('../../features/background', () => ({ preload: vi.fn(async () => {}) }));
    vi.doMock('../../features/world', () => ({
      invoke: vi.fn(async () => {}),
      prepare: vi.fn(async () => {}),
    }));
    vi.doMock('../../features/paper', () => ({
      invoke: vi.fn(async () => {}),
      prepare: vi.fn(async () => {}),
    }));
    vi.doMock('../../features/devices-pill', async () => (
      options.devicesPillLoader ? options.devicesPillLoader() : { mountDevicesPill }
    ));
    vi.doMock('../../surfaces/conversation-dock', async () => (
      options.convDockLoader
        ? options.convDockLoader()
        : {
            createRuntimeDockHostPorts: () => ({}),
            mountConversationDock,
          }
    ));

    const { startApplication } = await import('../../application');
    await startApplication();
    return {
      services,
      ensureBg,
      mountDevicesPill,
      mountConversationDock,
      dockCtrl,
      navigate: async (page: 'chat' | 'paper' | 'world' | 'devices' | 'knowledge') => {
        window.location.hash = `#/${page}`;
        await navigateLoader(page);
      },
    };
  }

  async function flushModuleLoads() {
    await new Promise((resolve) => setTimeout(resolve, 0));
    await flushMicrotasks(12);
    await new Promise((resolve) => setTimeout(resolve, 0));
    await flushMicrotasks(12);
  }

  it('skips mountDevicesPill if navigated to #/world before chunk resolves and retries once on next chat visit', async () => {
    const pillGate = deferred<void>();
    const mountDevicesPill = vi.fn();
    let loads = 0;
    const harness = await bootApplicationHarness({
      devicesPillLoader: async () => {
        loads += 1;
        await pillGate.promise;
        return { mountDevicesPill };
      },
    });
    localStorage.setItem('tofu_conv_dock_open', '0');

    await harness.navigate('chat');
    await vi.waitFor(() => expect(loads).toBe(1), { timeout: 1000 });
    // Rapid return to #/world before devices-pill finishes loading.
    window.location.hash = '#/world';
    pillGate.resolve();
    await flushModuleLoads();

    expect(loads).toBe(1);
    expect(mountDevicesPill).not.toHaveBeenCalled();

    // Returning to #/chat retries cleanly and mounts exactly once.
    await harness.navigate('chat');
    await vi.waitFor(() => expect(mountDevicesPill).toHaveBeenCalledTimes(1), { timeout: 1000 });

    // Further navigation does not double-mount.
    await harness.navigate('paper');
    await flushModuleLoads();
    expect(mountDevicesPill).toHaveBeenCalledTimes(1);
  });

  it('does not double-mount devices-pill across concurrent chat visits while in flight and retries after rejection', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let shouldFail = true;
    let secondStarts = 0;
    const secondGate = deferred<void>();
    const mountDevicesPill = vi.fn();
    const harness = await bootApplicationHarness({
      devicesPillLoader: async () => {
        if (shouldFail) {
          shouldFail = false;
          throw new Error('pill load failed');
        }
        secondStarts += 1;
        await secondGate.promise;
        return { mountDevicesPill };
      },
    });
    localStorage.setItem('tofu_conv_dock_open', '0');

    await harness.navigate('chat');
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1), { timeout: 1000 });
    expect(mountDevicesPill).not.toHaveBeenCalled();

    // Retry while toggling #/chat -> #/world -> #/chat before the chunk resolves.
    await harness.navigate('chat');
    await vi.waitFor(() => expect(secondStarts).toBe(1), { timeout: 1000 });
    window.location.hash = '#/world';
    await harness.navigate('chat');
    secondGate.resolve();
    await vi.waitFor(() => expect(mountDevicesPill).toHaveBeenCalledTimes(1), { timeout: 1000 });
    await flushModuleLoads();
    expect(mountDevicesPill).toHaveBeenCalledTimes(1);
  });

  it('resets conv dock state when setConversationDockOpen resolves after returning to #/world without docked chat', async () => {
    let dockStarts = 0;
    const dockGate = deferred<void>();
    let dockOpen = false;
    const dockCtrl = {
      refresh: vi.fn(() => ({ activityBadge: 0, hasLiveWork: false })),
      setOpen: vi.fn((next: boolean) => { dockOpen = next; }),
      isOpen: vi.fn(() => dockOpen),
      getModel: vi.fn(() => ({ activityBadge: 3, hasLiveWork: true })),
    };
    const harness = await bootApplicationHarness({
      convDockLoader: async () => {
        dockStarts += 1;
        await dockGate.promise;
        return {
          createRuntimeDockHostPorts: () => ({}),
          mountConversationDock: () => dockCtrl,
        };
      },
    });
    localStorage.setItem('tofu_conv_dock_open', '1');
    const host = document.getElementById('convDock')!;
    const backdrop = document.getElementById('convDockBackdrop')!;
    const toggleBtn = document.getElementById('convDockToggleBtn')!;

    await harness.navigate('chat');
    await vi.waitFor(() => expect(dockStarts).toBe(1), { timeout: 1000 });
    expect(document.body.classList.contains('conv-dock-open')).toBe(true);
    expect(host.hidden).toBe(false);

    // Navigate back to #/world (no docked chat) while conversation-dock chunk is loading.
    window.location.hash = '#/world';
    delete document.body.dataset.conversationDock;
    dockGate.resolve();
    await vi.waitFor(() => expect(document.body.classList.contains('conv-dock-open')).toBe(false), { timeout: 1000 });

    expect(dockCtrl.setOpen).not.toHaveBeenCalledWith(true);
    expect(host.hidden).toBe(true);
    expect(backdrop.hidden).toBe(true);
    expect(toggleBtn.getAttribute('aria-expanded')).toBe('false');
    expect(localStorage.getItem('tofu_conv_dock_open')).toBe('1');

    // Returning to #/chat re-opens the dock because convDockOpen was reset to false.
    await harness.navigate('chat');
    await vi.waitFor(() => expect(dockCtrl.setOpen).toHaveBeenCalledWith(true), { timeout: 1000 });
    expect(document.body.classList.contains('conv-dock-open')).toBe(true);
    expect(host.hidden).toBe(false);
    expect(toggleBtn.getAttribute('aria-expanded')).toBe('true');
  });

  it('ignores superseded open calls across concurrent toggle sequences while conversation dock loads', async () => {
    let dockStarts = 0;
    const dockGate = deferred<void>();
    let dockOpen = false;
    const dockCtrl = {
      refresh: vi.fn(() => ({ activityBadge: 0, hasLiveWork: false })),
      setOpen: vi.fn((next: boolean) => { dockOpen = next; }),
      isOpen: vi.fn(() => dockOpen),
      getModel: vi.fn(() => ({ activityBadge: 1, hasLiveWork: false })),
    };
    const harness = await bootApplicationHarness({
      convDockLoader: async () => {
        dockStarts += 1;
        await dockGate.promise;
        return {
          createRuntimeDockHostPorts: () => ({}),
          mountConversationDock: () => dockCtrl,
        };
      },
    });
    localStorage.setItem('tofu_conv_dock_open', '0');
    const openDock = harness.services.get('openConversationDock') as () => void;
    const closeDock = harness.services.get('closeConversationDock') as () => void;

    await harness.navigate('chat');
    openDock();
    await vi.waitFor(() => expect(dockStarts).toBe(1), { timeout: 1000 });
    closeDock();
    openDock();
    dockGate.resolve();
    await vi.waitFor(() => expect(dockCtrl.setOpen).toHaveBeenCalledTimes(1), { timeout: 1000 });
    await flushModuleLoads();

    expect(dockCtrl.setOpen).toHaveBeenCalledTimes(1);
    expect(dockCtrl.setOpen).toHaveBeenCalledWith(true);
    expect(document.body.classList.contains('conv-dock-open')).toBe(true);
  });

  it('allows conversation dock to finish opening in #/world when docked chat is active', async () => {
    let dockStarts = 0;
    const dockGate = deferred<void>();
    let dockOpen = false;
    const dockCtrl = {
      refresh: vi.fn(() => ({ activityBadge: 0, hasLiveWork: false })),
      setOpen: vi.fn((next: boolean) => { dockOpen = next; }),
      isOpen: vi.fn(() => dockOpen),
      getModel: vi.fn(() => ({ activityBadge: 1, hasLiveWork: false })),
    };
    const harness = await bootApplicationHarness({
      convDockLoader: async () => {
        dockStarts += 1;
        await dockGate.promise;
        return {
          createRuntimeDockHostPorts: () => ({}),
          mountConversationDock: () => dockCtrl,
        };
      },
    });
    localStorage.setItem('tofu_conv_dock_open', '1');

    await harness.navigate('chat');
    await vi.waitFor(() => expect(dockStarts).toBe(1), { timeout: 1000 });
    window.location.hash = '#/world';
    document.body.dataset.conversationDock = 'chat';
    dockGate.resolve();
    await vi.waitFor(() => expect(dockCtrl.setOpen).toHaveBeenCalledTimes(1), { timeout: 1000 });

    expect(dockCtrl.setOpen).toHaveBeenCalledWith(true);
    expect(document.body.classList.contains('conv-dock-open')).toBe(true);
  });

  it('defers turn-intent until used and forwards submitTurnIntent with retry after failure', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let loads = 0;
    let shouldFail = true;
    const submitImpl = vi.fn(async (convId: string, input: unknown) => ({ ok: true, convId, input }));
    const harness = await bootApplicationHarness({
      turnIntentLoader: async () => {
        loads += 1;
        if (shouldFail) {
          shouldFail = false;
          throw new Error('turn-intent load failed');
        }
        return {
          submitTurnIntent: submitImpl,
          attachPendingComposerIntent: vi.fn(),
          peekPendingComposerIntent: vi.fn(() => null),
          consumePendingComposerIntent: vi.fn(() => null),
          clearPendingComposerIntent: vi.fn(),
        };
      },
    });

    const peek = harness.services.get('peekPendingComposerIntent') as () => unknown;
    const consume = harness.services.get('consumePendingComposerIntent') as () => unknown;
    const clear = harness.services.get('clearPendingComposerIntent') as () => void;
    const submit = harness.services.get('submitTurnIntent') as (
      convId: string,
      input: { intent: string; displayLabel?: string },
    ) => Promise<unknown>;

    expect(loads).toBe(0);
    expect(peek()).toBeNull();
    expect(consume()).toBeNull();
    clear();
    expect(loads).toBe(0);

    const firstErr = await submit('conv-1', { intent: 'deliverables.start' }).catch((err: unknown) => err) as
      (Error & { cause?: Error }) | undefined;
    expect(firstErr).toBeInstanceOf(Error);
    expect(`${firstErr?.message ?? ''} ${firstErr?.cause?.message ?? ''}`).toContain('turn-intent load failed');
    expect(loads).toBe(1);

    const res = await submit('conv-1', { intent: 'deliverables.start', displayLabel: 'Deck' });
    expect(loads).toBe(2);
    expect(submitImpl).toHaveBeenCalledTimes(1);
    expect(submitImpl).toHaveBeenCalledWith('conv-1', { intent: 'deliverables.start', displayLabel: 'Deck' });
    expect(res).toEqual({ ok: true, convId: 'conv-1', input: { intent: 'deliverables.start', displayLabel: 'Deck' } });
    expect(warn).not.toHaveBeenCalled();
  });

  it('cancels in-flight turn-intent attach on clear or consume and replays only the latest attach', async () => {
    const gate = deferred<void>();
    let booted = false;
    let loads = 0;
    let stored: Record<string, unknown> | null = null;
    const attachImpl = vi.fn((intent: Record<string, unknown>, _options?: unknown) => {
      stored = { ...intent, badgeLabel: intent.displayLabel ?? intent.intent };
      return stored;
    });
    const clearImpl = vi.fn(() => { stored = null; });
    const harness = await bootApplicationHarness({
      turnIntentLoader: async () => {
        loads += 1;
        if (!booted) throw new Error('turn-intent loaded eagerly');
        await gate.promise;
        return {
          submitTurnIntent: vi.fn(),
          attachPendingComposerIntent: attachImpl,
          peekPendingComposerIntent: vi.fn(() => stored),
          consumePendingComposerIntent: vi.fn(() => {
            const cur = stored;
            stored = null;
            return cur;
          }),
          clearPendingComposerIntent: clearImpl,
        };
      },
    });

    booted = true;
    const attach = harness.services.get('attachPendingComposerIntent') as (
      intent: { intent: string; displayLabel?: string; params?: Record<string, unknown> },
      options?: { focusComposer?: boolean },
    ) => unknown;
    const peek = harness.services.get('peekPendingComposerIntent') as () => Record<string, unknown> | null;
    const consume = harness.services.get('consumePendingComposerIntent') as () => Record<string, unknown> | null;
    const clear = harness.services.get('clearPendingComposerIntent') as () => void;

    attach({ intent: 'deliverables.start', displayLabel: 'First' }, { focusComposer: false });
    expect(peek()).toEqual({ intent: 'deliverables.start', displayLabel: 'First', badgeLabel: 'First' });
    clear();
    expect(peek()).toBeNull();

    attach({ intent: 'deliverables.start', displayLabel: 'Consumed', params: { topic: 'a', skip: undefined } });
    expect(consume()).toEqual({ intent: 'deliverables.start', displayLabel: 'Consumed', params: { topic: 'a' } });
    expect(peek()).toBeNull();

    gate.resolve();
    await flushModuleLoads();
    expect(loads).toBe(1);
    expect(attachImpl).not.toHaveBeenCalled();

    attach({ intent: 'slides.from_plan', displayLabel: 'After load' });
    expect(attachImpl).toHaveBeenCalledTimes(1);
    expect(attachImpl).toHaveBeenCalledWith({ intent: 'slides.from_plan', displayLabel: 'After load' }, undefined);
    clear();
    expect(clearImpl).toHaveBeenCalledTimes(1);
  });

  it('replays only the newest queued attach when turn-intent resolves', async () => {
    const gate = deferred<void>();
    let booted = false;
    let stored: Record<string, unknown> | null = null;
    const attachImpl = vi.fn((intent: Record<string, unknown>, _options?: unknown) => {
      stored = { ...intent, badgeLabel: intent.displayLabel ?? intent.intent };
      return stored;
    });
    const harness = await bootApplicationHarness({
      turnIntentLoader: async () => {
        if (!booted) throw new Error('turn-intent loaded eagerly');
        await gate.promise;
        return {
          submitTurnIntent: vi.fn(),
          attachPendingComposerIntent: attachImpl,
          peekPendingComposerIntent: vi.fn(() => stored),
          consumePendingComposerIntent: vi.fn(() => null),
          clearPendingComposerIntent: vi.fn(() => { stored = null; }),
        };
      },
    });

    booted = true;
    const attach = harness.services.get('attachPendingComposerIntent') as (
      intent: { intent: string; displayLabel?: string },
      options?: { placeholder?: string },
    ) => unknown;

    attach({ intent: 'deliverables.start', displayLabel: 'Old' }, { placeholder: 'old' });
    attach({ intent: 'deliverables.start', displayLabel: 'New' }, { placeholder: 'new' });
    gate.resolve();
    await vi.waitFor(() => expect(attachImpl).toHaveBeenCalledTimes(1), { timeout: 1000 });
    expect(attachImpl).toHaveBeenCalledWith(
      { intent: 'deliverables.start', displayLabel: 'New' },
      { placeholder: 'new' },
    );
  });

  it('clears queued turn-intent attach when lazy import rejects', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let shouldFail = true;
    const attachImpl = vi.fn((intent: Record<string, unknown>) => intent);
    const harness = await bootApplicationHarness({
      turnIntentLoader: async () => {
        if (shouldFail) {
          shouldFail = false;
          throw new Error('network error');
        }
        return {
          submitTurnIntent: vi.fn(),
          attachPendingComposerIntent: attachImpl,
          peekPendingComposerIntent: vi.fn(() => null),
          consumePendingComposerIntent: vi.fn(() => null),
          clearPendingComposerIntent: vi.fn(),
        };
      },
    });

    const attach = harness.services.get('attachPendingComposerIntent') as (
      intent: { intent: string; displayLabel?: string },
    ) => unknown;
    const peek = harness.services.get('peekPendingComposerIntent') as () => unknown;

    attach({ intent: 'deliverables.start', displayLabel: 'Oops' });
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1), { timeout: 1000 });
    expect(peek()).toBeNull();

    attach({ intent: 'deliverables.start', displayLabel: 'Retry' });
    await vi.waitFor(() => expect(attachImpl).toHaveBeenCalledTimes(1), { timeout: 1000 });
  });
});

describe('project_state.js lazy project-context loading', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    document.body.innerHTML = '';
  });

  function mountProjectState(loadLazyFeature: (feature: string, load: () => Promise<unknown>) => Promise<unknown>) {
    document.body.innerHTML =
      '<div class="project-bar" id="projectBar" data-active="false">'
      + '<button type="button" id="projectBarFolders">'
      + '<span class="project-location-name">Attach project</span>'
      + '<span class="project-location-count" hidden></span>'
      + '</button>'
      + '<button type="button" id="autoApplyToggle" hidden><span class="autoapply-label">Auto</span></button>'
      + '</div>'
      + '<span id="projectBadge"></span>'
      + '<button id="projectToggle"></button>';

    const projectState: Record<string, unknown> = {
      active: false, path: '', extraRoots: [], readOnly: false, crossDC: null,
    };
    const openProjectModal = vi.fn();
    const runtimeScope: Record<string, unknown> = { openProjectModal };
    const { _updateProjectUI } = new Function(
      'runtimeScope', 'projectState', 'autoApplyWrites', 'activeConvId', 'conversations',
      'pendingImages', 'pendingPdfTexts', 'pendingVideos', 't',
      'createConversationProjectController', 'loadLazyFeature',
      'getActiveConv', 'captureActiveConversationSettings', 'debugLog',
      'noteConversationProjectChoice', 'reconcileConversationCatalogMetadata',
      'persistConversationSettings', 'projectStatusMatchesWorkspace', 'Api',
      `${projectStateSource}\nreturn { _updateProjectUI };`,
    )(
      runtimeScope, projectState, true, 'conv-1', [],
      [], [], [], (key: string) => key,
      () => ({ begin: vi.fn(), chooseDraft: vi.fn(), restore: vi.fn(), beginEnrichment: () => () => true, beginMutation: () => () => true, capture: () => () => true }),
      loadLazyFeature,
      () => null, vi.fn(), vi.fn(),
      vi.fn(), vi.fn(), vi.fn(), () => true, { project: { rescan: vi.fn(), status: vi.fn(), setPaths: vi.fn() } },
    ) as { _updateProjectUI: () => void };

    return {
      projectState,
      openProjectModal,
      _updateProjectUI,
      bar: document.getElementById('projectBar')!,
      trigger: document.getElementById('projectBarFolders')!,
    };
  }

  it('stays unloaded while inactive, opens modal once on trigger click, and does not double-fire after mount', async () => {
    const updates: Array<{ roots: unknown[]; status: string }> = [];
    let currentRoots: unknown[] = [];
    let triggerToggle: (() => void) | null = null;
    const createProjectContext = vi.fn((ports: { bar: HTMLElement; manage: () => void }) => {
      const btn = ports.bar.querySelector('#projectBarFolders')!;
      triggerToggle = () => { if (!currentRoots.length) ports.manage(); };
      btn.addEventListener('click', triggerToggle);
      return {
        update: vi.fn((value: { roots: unknown[]; status: string }) => {
          currentRoots = value.roots;
          updates.push(value);
          ports.bar.dataset.active = String(value.roots.length > 0);
        }),
        destroy: vi.fn(() => {
          if (triggerToggle) btn.removeEventListener('click', triggerToggle);
        }),
      };
    });
    const gate = deferred<{ createProjectContext: typeof createProjectContext }>();
    const loadLazyFeature = vi.fn(() => gate.promise);
    const { projectState, openProjectModal, _updateProjectUI, trigger } = mountProjectState(loadLazyFeature);

    _updateProjectUI();
    _updateProjectUI();
    expect(loadLazyFeature).not.toHaveBeenCalled();

    trigger.click();
    expect(openProjectModal).toHaveBeenCalledTimes(1);

    projectState.active = true;
    projectState.path = '/repo-a';
    _updateProjectUI();
    expect(loadLazyFeature).toHaveBeenCalledTimes(1);
    expect(loadLazyFeature).toHaveBeenCalledWith('projectContext', expect.any(Function));

    // Switch to another repo before the chunk resolves; only the latest state should be applied.
    projectState.path = '/repo-b';
    _updateProjectUI();
    expect(loadLazyFeature).toHaveBeenCalledTimes(1);

    gate.resolve({ createProjectContext });
    await flushMicrotasks(8);
    expect(createProjectContext).toHaveBeenCalledTimes(1);
    expect(updates).toEqual([{ roots: [{ path: '/repo-b', readOnly: false }], status: '' }]);

    // After clearing back to inactive, clicking trigger still fires openProjectModal only once.
    projectState.active = false;
    projectState.path = '';
    _updateProjectUI();
    trigger.click();
    expect(openProjectModal).toHaveBeenCalledTimes(2);
  });

  it('skips mounting when switched back to inactive before resolve and retries after load failure', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const createProjectContext = vi.fn(() => ({ update: vi.fn(), destroy: vi.fn() }));
    const gate = deferred<{ createProjectContext: typeof createProjectContext }>();
    let failFirst = true;
    const loadLazyFeature = vi.fn(async () => {
      if (failFirst) {
        failFirst = false;
        throw new Error('chunk failed');
      }
      return gate.promise;
    });
    const { projectState, openProjectModal, _updateProjectUI, bar, trigger } = mountProjectState(loadLazyFeature);

    projectState.active = true;
    projectState.path = '/repo-a';
    _updateProjectUI();
    await flushMicrotasks(8);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(createProjectContext).not.toHaveBeenCalled();

    // Retry starts a fresh import; deactivate before it resolves.
    _updateProjectUI();
    expect(loadLazyFeature).toHaveBeenCalledTimes(2);
    projectState.active = false;
    projectState.path = '';
    _updateProjectUI();
    gate.resolve({ createProjectContext });
    await flushMicrotasks(8);

    expect(createProjectContext).not.toHaveBeenCalled();
    expect(bar.dataset.active).toBe('false');
    trigger.click();
    expect(openProjectModal).toHaveBeenCalledTimes(1);

    // Re-activating mounts synchronously using the cached module without re-fetching.
    projectState.active = true;
    projectState.path = '/repo-c';
    _updateProjectUI();
    expect(loadLazyFeature).toHaveBeenCalledTimes(2);
    expect(createProjectContext).toHaveBeenCalledTimes(1);
  });
});

describe('conversation_turn_store.js lazy choice-interaction ports', () => {
  function mountGuidanceAnswerPorts(loadLazyFeature: (feature: string, load: () => Promise<unknown>) => Promise<unknown>) {
    const start = conversationTurnStoreSource.indexOf('function _guidanceAnswerPorts(');
    const end = conversationTurnStoreSource.indexOf('const _GUIDANCE_TRANSLATION_SEPARATOR');
    expect(start).toBeGreaterThan(-1);
    expect(end).toBeGreaterThan(start);
    const slice = conversationTurnStoreSource.slice(start, end);
    const runtimeScope: Record<string, unknown> = {};
    const createTurnCommandId = vi.fn(() => 'cmd-123');
    const t = vi.fn((key: string) => (key === 'rich.submit' ? 'Send' : key));
    const loadConversation = vi.fn(async () => {});
    const replyToGuidanceInChat = vi.fn(async () => 'sent' as const);
    const _guidanceDisplayTranslation = vi.fn(async () => null);
    new Function(
      'runtimeScope', 'createTurnCommandId', 't', 'loadLazyFeature',
      '_guidanceDisplayTranslation', 'getActiveConv', 'loadConversation', 'replyToGuidanceInChat',
      slice,
    )(
      runtimeScope, createTurnCommandId, t, loadLazyFeature,
      _guidanceDisplayTranslation, () => ({ id: 'conv-1' }), loadConversation, replyToGuidanceInChat,
    );
    return {
      guidanceAnswerPorts: runtimeScope.guidanceAnswerPorts as (
        convId: string,
        turnId: string,
        options?: { deferDisplayTranslation?: boolean },
      ) => {
        commandId: () => string;
        text: (key: string, fallback: string) => string;
        load: (id: string, signal: AbortSignal) => Promise<unknown>;
        display: (id: string, signal: AbortSignal) => Promise<unknown>;
        submit: (id: string, response: string, cmdId: string, signal: AbortSignal) => Promise<unknown>;
      },
      createTurnCommandId,
    };
  }

  it('forwards commandId/text synchronously, memoizes load/display/submit per instance, and resets on failure', async () => {
    let shouldFail = true;
    const factories: Array<Record<string, unknown>> = [];
    const innerLoad = vi.fn(async (id: string) => ({ interactionId: id, state: 'pending' }));
    const innerDisplay = vi.fn(async (id: string) => ({ displayQuestion: `Q:${id}` }));
    const innerSubmit = vi.fn(async (id: string, response: string, cmdId: string) => ({ id, response, cmdId }));
    const createAuthenticatedChoiceInteractionPorts = vi.fn((deps: Record<string, unknown>) => {
      factories.push(deps);
      return {
        commandId: deps.commandId,
        text: deps.text,
        load: innerLoad,
        display: innerDisplay,
        submit: innerSubmit,
      };
    });
    const loadLazyFeature = vi.fn(async () => {
      if (shouldFail) {
        shouldFail = false;
        throw new Error('choice chunk failed');
      }
      return { createAuthenticatedChoiceInteractionPorts };
    });

    const { guidanceAnswerPorts } = mountGuidanceAnswerPorts(loadLazyFeature);
    const opts = { deferDisplayTranslation: true };
    const ports = guidanceAnswerPorts('conv-1', 'turn-1', opts);
    opts.deferDisplayTranslation = false;

    expect(loadLazyFeature).not.toHaveBeenCalled();
    expect(ports.commandId()).toBe('cmd-123');
    expect(ports.text('rich.submit', 'Submit')).toBe('Send');
    expect(ports.text('missing.key', 'Fallback')).toBe('Fallback');
    expect(loadLazyFeature).not.toHaveBeenCalled();

    const controller = new AbortController();
    await expect(ports.load('g-1', controller.signal)).rejects.toThrow('choice chunk failed');
    expect(loadLazyFeature).toHaveBeenCalledTimes(1);

    // Retry succeeds and spread callers keep sharing the same memoized inner port instance.
    const spread = { ...ports };
    await expect(spread.load('g-1', controller.signal)).resolves.toEqual({ interactionId: 'g-1', state: 'pending' });
    await expect(spread.display('g-1', controller.signal)).resolves.toEqual({ displayQuestion: 'Q:g-1' });
    await expect(spread.submit('g-1', 'yes', 'cmd-1', controller.signal)).resolves.toEqual({
      id: 'g-1', response: 'yes', cmdId: 'cmd-1',
    });
    expect(loadLazyFeature).toHaveBeenCalledTimes(2);
    expect(createAuthenticatedChoiceInteractionPorts).toHaveBeenCalledTimes(1);
    expect(factories[0]).toMatchObject({
      conversationId: 'conv-1',
      turnId: 'turn-1',
      deferDisplayTranslation: true,
    });

    // A second wrapper instance instantiates its own inner port state.
    const other = guidanceAnswerPorts('conv-2', 'turn-2');
    await other.load('g-2', controller.signal);
    expect(createAuthenticatedChoiceInteractionPorts).toHaveBeenCalledTimes(2);
  });
});
