// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import proxySource from '../../runtime/sections/presence_proxy.js?raw';
import presenceSource from '../../runtime/sections/presence.js?raw';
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
});
