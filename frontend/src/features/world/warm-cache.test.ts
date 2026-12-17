// @vitest-environment jsdom
/** Round-trip warm-asset cache reuse, eviction, teardown, and layout-read ordering specs for `#/world`. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { WorldLive } from './live';
import type { WorldShell } from './app';
import { ATLAS } from './assets/manifest.generated';

const liveMocks = vi.hoisted(() => {
  const instances: Array<{
    start: ReturnType<typeof vi.fn>;
    stop: ReturnType<typeof vi.fn>;
    park: ReturnType<typeof vi.fn>;
    resume: ReturnType<typeof vi.fn>;
  }> = [];
  const bindings = new Map<string, unknown>();
  let licensingStatusImpl: () => Promise<{ tier?: string | null } | null> = async () => ({ tier: 'self_hosted' });
  const licensingStatus = vi.fn(() => licensingStatusImpl());
  let projectModuleLoads = 0;
  const confirmOwnerQuestionDefault = vi.fn(async () => ({}));
  let lastShell: WorldShell | null = null;
  return {
    instances,
    bindings,
    licensingStatus,
    setLicensingStatus(fn: () => Promise<{ tier?: string | null } | null>) { licensingStatusImpl = fn; },
    get projectModuleLoads() { return projectModuleLoads; },
    incProjectModuleLoads() { projectModuleLoads += 1; },
    confirmOwnerQuestionDefault,
    get lastShell() { return lastShell; },
    set lastShell(shell: WorldShell | null) { lastShell = shell; },
  };
});

vi.mock('./app', async importOriginal => {
  const actual = await importOriginal<typeof import('./app')>();
  return {
    ...actual,
    mountWorld: ((root, shell, options) => {
      liveMocks.lastShell = shell;
      return actual.mountWorld(root, shell, options);
    }) as typeof actual.mountWorld,
  };
});

vi.mock('./live', () => ({
  createWorldLive: (initialOnChange: () => void): WorldLive => {
    let currentOnChange: (() => void) | null = initialOnChange;
    const start = vi.fn(async () => { currentOnChange?.(); });
    const stop = vi.fn(() => { currentOnChange = null; });
    const park = vi.fn(() => { currentOnChange = null; });
    const resume = vi.fn((next?: () => void) => {
      if (next) currentOnChange = next;
      currentOnChange?.();
    });
    liveMocks.instances.push({ start, stop, park, resume });
    return {
      state: {
        started: true,
        loading: false,
        error: null,
        facts: null,
        factsStatus: 'ready',
        factsError: null,
        teams: [],
        payroll: null,
        payrollStatus: 'ready',
        payrollDate: '2026-12-17',
        conversations: [],
        conversationsStatus: 'ready',
        activity: null,
      },
      deliverables: {
        subscribe: () => () => {},
        read: async () => ({ items: [], nextCursor: null }),
        cancel() {},
      },
      start,
      stop,
      park,
      resume,
      retryDiscovery() {},
      cancelFacts() {},
      retryFacts() {},
    } as unknown as WorldLive;
  },
}));

vi.mock('../../api/endpoint-registry/licensing', () => ({
  createLicensingEndpoints: () => ({
    status: liveMocks.licensingStatus,
  }),
}));

vi.mock('../../api/endpoint-registry/project', () => {
  liveMocks.incProjectModuleLoads();
  return {
    createProjectEndpoints: () => ({
      confirmOwnerQuestionDefault: liveMocks.confirmOwnerQuestionDefault,
      reviveCoordinatorProgress: vi.fn(async () => ({})),
      pruneCoordinatorProgress: vi.fn(async () => ({})),
      ensureGlobalRouter: vi.fn(async () => null),
    }),
  };
});

vi.mock('../../runtime-bridge', () => ({
  invokeFeatureEntry: vi.fn(),
}));
vi.mock('../../feature-registry', () => ({
  featureRegistry: {},
  readLiveRuntimeBinding: (name: string) => liveMocks.bindings.get(name),
}));
vi.mock('../lead-deliverables/open', () => ({
  cancelPendingReveal: vi.fn(),
  openConversationTurn: vi.fn(),
  createDeliverableOpener: () => ({ open: () => false }),
  runtimeOpenPorts: (p: unknown) => p,
}));
vi.mock('../../application-shell/landing', () => ({
  rememberLanding: vi.fn(),
}));

import { showWorkspace } from '../../application-shell/page-host';
import { evictWarmWorldAssets, openWorld } from '../world';
import { createWorldArt } from './art';
import { createSceneLayerStore } from './scene-layers';

interface FakeBitmap {
  width: number;
  height: number;
  closed: number;
  close(): void;
}

function makeBitmap(width: number, height: number): FakeBitmap {
  const bmp: FakeBitmap = {
    width,
    height,
    closed: 0,
    close() { bmp.closed += 1; },
  };
  return bmp;
}

async function flushMicrotasks(turns = 12): Promise<void> {
  for (let i = 0; i < turns; i += 1) await Promise.resolve();
}

describe('#/world warm-asset cache lifecycle', () => {
  const origFetch = globalThis.fetch;
  const origCreateImageBitmap = globalThis.createImageBitmap;
  const origImage = globalThis.Image;
  const origDOMMatrix = globalThis.DOMMatrix;
  const origResizeObserver = globalThis.ResizeObserver;
  const origIntersectionObserver = globalThis.IntersectionObserver;
  const origDpr = Object.getOwnPropertyDescriptor(window, 'devicePixelRatio');

  let activeIntervals: Set<number>;
  let activeTimeouts: Set<number>;
  let activeRafs: Map<number, FrameRequestCallback>;
  let nextTimerId: number;
  let nextRafId: number;
  let createdCanvases: HTMLCanvasElement[];
  let bitmapsByUrl: Map<string, FakeBitmap[]>;
  let imageDecodeCalls: number;
  let resizeObservers: Array<{ cb: ResizeObserverCallback; targets: Set<Element>; disconnected: boolean }>;

  function setDpr(value: number): void {
    Object.defineProperty(window, 'devicePixelRatio', { configurable: true, value });
  }

  function runRaf(now: number): void {
    const batch = [...activeRafs.entries()];
    activeRafs.clear();
    for (const [, cb] of batch) cb(now);
  }

  function triggerResize(width: number, height: number): void {
    for (const ro of resizeObservers) {
      if (ro.disconnected) continue;
      for (const target of ro.targets) {
        ro.cb(
          [{ target, contentRect: { width, height } } as ResizeObserverEntry],
          {} as ResizeObserver,
        );
      }
    }
  }

  beforeEach(() => {
    document.body.innerHTML = '<div id="worldPageContainer"></div>';
    document.documentElement.dataset.theme = 'dark';
    document.body.dataset.workspace = 'chat';
    setDpr(1);
    liveMocks.instances.length = 0;
    liveMocks.bindings.clear();
    liveMocks.setLicensingStatus(async () => ({ tier: 'self_hosted' }));
    liveMocks.licensingStatus.mockClear();
    liveMocks.confirmOwnerQuestionDefault.mockClear();
    liveMocks.lastShell = null;
    createdCanvases = [];
    bitmapsByUrl = new Map();
    imageDecodeCalls = 0;
    resizeObservers = [];
    activeIntervals = new Set();
    activeTimeouts = new Set();
    activeRafs = new Map();
    nextTimerId = 1;
    nextRafId = 1;

    vi.spyOn(window, 'setInterval').mockImplementation((() => {
      const id = nextTimerId++;
      activeIntervals.add(id);
      return id as unknown as ReturnType<typeof setInterval>;
    }) as typeof window.setInterval);
    vi.spyOn(window, 'clearInterval').mockImplementation(((id?: number) => {
      if (id !== undefined) activeIntervals.delete(id);
    }) as typeof window.clearInterval);
    vi.spyOn(window, 'setTimeout').mockImplementation((() => {
      const id = nextTimerId++;
      activeTimeouts.add(id);
      return id as unknown as ReturnType<typeof setTimeout>;
    }) as typeof window.setTimeout);
    vi.spyOn(window, 'clearTimeout').mockImplementation(((id?: number) => {
      if (id !== undefined) activeTimeouts.delete(id);
    }) as typeof window.clearTimeout);
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb: FrameRequestCallback) => {
      const id = nextRafId++;
      activeRafs.set(id, cb);
      return id;
    });
    vi.spyOn(window, 'cancelAnimationFrame').mockImplementation((id: number) => {
      activeRafs.delete(id);
    });

    globalThis.DOMMatrix = class {
      constructor(public values?: number[]) {}
    } as unknown as typeof DOMMatrix;

    globalThis.ResizeObserver = class {
      private record: { cb: ResizeObserverCallback; targets: Set<Element>; disconnected: boolean };
      constructor(cb: ResizeObserverCallback) {
        this.record = { cb, targets: new Set(), disconnected: false };
        resizeObservers.push(this.record);
      }
      observe(target: Element) { this.record.targets.add(target); }
      unobserve(target: Element) { this.record.targets.delete(target); }
      disconnect() { this.record.disconnected = true; this.record.targets.clear(); }
    } as unknown as typeof ResizeObserver;

    globalThis.IntersectionObserver = class {
      constructor(private cb: IntersectionObserverCallback) {}
      observe(target: Element) {
        this.cb([{ target, isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver);
      }
      unobserve() {}
      disconnect() {}
    } as unknown as typeof IntersectionObserver;

    const origCreate = document.createElement.bind(document);
    vi.spyOn(document, 'createElement').mockImplementation(((tagName: string, options?: ElementCreationOptions) => {
      const el = origCreate(tagName, options);
      if (tagName.toLowerCase() === 'canvas') {
        const canvas = el as HTMLCanvasElement;
        let transform = { a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 };
        const grad = { addColorStop() {} };
        const ctx = {
          canvas,
          globalAlpha: 1,
          globalCompositeOperation: 'source-over',
          fillStyle: '',
          strokeStyle: '',
          lineWidth: 1,
          font: '12px sans-serif',
          textAlign: 'left',
          textBaseline: 'alphabetic',
          imageSmoothingEnabled: true,
          imageSmoothingQuality: 'low',
          save() {},
          restore() {},
          setTransform(a: number | typeof transform, b = 0, c = 0, d = 1, e = 0, f = 0) {
            transform = typeof a === 'object' ? { ...a } : { a, b, c, d, e, f };
          },
          getTransform: () => ({ ...transform }),
          scale() {},
          translate() {},
          rotate() {},
          beginPath() {},
          closePath() {},
          moveTo() {},
          lineTo() {},
          arc() {},
          arcTo() {},
          ellipse() {},
          rect() {},
          quadraticCurveTo() {},
          clip() {},
          fill() {},
          stroke() {},
          setLineDash() {},
          fillText() {},
          measureText: () => ({ width: 20 }),
          createPattern: () => ({ setTransform() {} }),
          createLinearGradient: () => grad,
          createRadialGradient: () => grad,
          clearRect: vi.fn(),
          fillRect() {},
          drawImage: vi.fn(),
        };
        vi.spyOn(canvas, 'getContext').mockReturnValue(ctx as unknown as CanvasRenderingContext2D);
        createdCanvases.push(canvas);
      }
      return el;
    }) as typeof document.createElement);

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => ({
      ok: true,
      blob: async () => ({ url: String(input) }) as unknown as Blob,
    } as Response));

    globalThis.createImageBitmap = vi.fn(async (blob: ImageBitmapSource) => {
      const url = (blob as unknown as { url: string }).url;
      const bmp = makeBitmap(512, 512);
      const list = bitmapsByUrl.get(url) ?? [];
      list.push(bmp);
      bitmapsByUrl.set(url, list);
      return bmp as unknown as ImageBitmap;
    }) as unknown as typeof createImageBitmap;

    class StubImage {
      src = '';
      async decode() {
        imageDecodeCalls += 1;
        return undefined;
      }
    }
    globalThis.Image = StubImage as unknown as typeof Image;

    showWorkspace('chat', false);
    evictWarmWorldAssets();
  });

  afterEach(() => {
    showWorkspace('chat', false);
    evictWarmWorldAssets();
    globalThis.fetch = origFetch;
    globalThis.createImageBitmap = origCreateImageBitmap;
    globalThis.Image = origImage;
    globalThis.DOMMatrix = origDOMMatrix;
    globalThis.ResizeObserver = origResizeObserver;
    globalThis.IntersectionObserver = origIntersectionObserver;
    if (origDpr) Object.defineProperty(window, 'devicePixelRatio', origDpr);
    vi.restoreAllMocks();
    document.body.innerHTML = '';
  });

  function renderSettledWorldFrame(): HTMLCanvasElement {
    triggerResize(1280, 720);
    runRaf(0);
    runRaf(250);
    runRaf(600);
    runRaf(1100);
    const floorCanvas = createdCanvases.find(
      c => !c.classList.contains('evo-stage-canvas') && c.width >= 1280 && c.height > 0,
    );
    expect(floorCanvas).toBeDefined();
    return floorCanvas!;
  }

  it('reuses cached WorldArt and SceneLayerStore across #/world -> #/chat -> #/world with 0 leaked timers or rAFs', async () => {
    const workspaceDuringFontRead: string[] = [];
    const origGetComputedStyle = window.getComputedStyle.bind(window);
    vi.spyOn(window, 'getComputedStyle').mockImplementation((el, pseudo) => {
      if (el === document.documentElement) {
        workspaceDuringFontRead.push(document.body.dataset.workspace || '');
      }
      return origGetComputedStyle(el, pseudo);
    });

    openWorld();
    expect(workspaceDuringFontRead).toEqual(['chat']);

    await flushMicrotasks();
    const firstViewport = document.querySelector<HTMLElement>('#worldPageContainer .w-office')!;
    expect(firstViewport.dataset.art).toBe('ready');
    const spriteCanvases = createdCanvases.filter(
      c => !c.classList.contains('evo-stage-canvas') && c.width > 0 && c.height > 0,
    );
    expect(spriteCanvases).toHaveLength(16);

    const floorCanvas = renderSettledWorldFrame();
    const decodeCallsAfterFirst = (globalThis.createImageBitmap as ReturnType<typeof vi.fn>).mock.calls.length;
    const svgCallsAfterFirst = imageDecodeCalls;
    const darkAtlas = bitmapsByUrl.get(ATLAS.url.dark)![0];
    expect(darkAtlas.closed).toBe(0);
    expect(activeIntervals.size).toBe(1);

    // Leave #/world -> #/chat: timers, intervals, and rAFs are all cleared; art and floor canvas stay warm.
    showWorkspace('chat', false);
    expect(activeIntervals.size).toBe(0);
    expect(activeRafs.size).toBe(0);
    expect(activeTimeouts.size).toBe(0);
    expect(darkAtlas.closed).toBe(0);
    expect(floorCanvas.width).toBeGreaterThanOrEqual(1280);
    expect(spriteCanvases.every(c => c.width > 0)).toBe(true);

    // Return to #/world: zero re-decodes, zero SVG re-rasterizations, ready immediately, and cached floor reused with 0 repaints.
    const floorClearRect = floorCanvas.getContext('2d')!.clearRect as unknown as ReturnType<typeof vi.fn>;
    const floorClearsBeforeReturn = floorClearRect.mock.calls.length;
    const canvasesBeforeReturn = createdCanvases.length;
    openWorld();
    const secondViewport = document.querySelector<HTMLElement>('#worldPageContainer .w-office')!;
    const secondStageCanvas = secondViewport.querySelector<HTMLCanvasElement>('.evo-stage-canvas')!;
    const secondStageDraw = secondStageCanvas.getContext('2d')!.drawImage as unknown as ReturnType<typeof vi.fn>;
    expect(secondViewport).not.toBe(firstViewport);
    expect(secondViewport.dataset.art).toBe('ready');
    expect((globalThis.createImageBitmap as ReturnType<typeof vi.fn>).mock.calls.length).toBe(decodeCallsAfterFirst);
    expect(imageDecodeCalls).toBe(svgCallsAfterFirst);

    triggerResize(1280, 720);
    runRaf(1200);
    runRaf(1300);
    runRaf(1400);
    const newOffscreenCanvases = createdCanvases
      .slice(canvasesBeforeReturn)
      .filter(c => !c.classList.contains('evo-stage-canvas') && c.width >= 1280);
    expect(newOffscreenCanvases).toHaveLength(0);
    expect(floorClearRect.mock.calls.length).toBe(floorClearsBeforeReturn);
    expect(secondStageDraw.mock.calls.some(args => args[0] === floorCanvas)).toBe(true);
    expect(floorCanvas.width).toBeGreaterThanOrEqual(1280);
    expect(activeIntervals.size).toBe(1);

    showWorkspace('chat', false);
    expect(activeIntervals.size).toBe(0);
    expect(activeRafs.size).toBe(0);
    expect(activeTimeouts.size).toBe(0);
    expect(darkAtlas.closed).toBe(0);
  });

  it('evicts and disposes cached art and layers on theme change while off #/world', async () => {
    openWorld();
    await flushMicrotasks();
    const spriteCanvases = createdCanvases.filter(
      c => !c.classList.contains('evo-stage-canvas') && c.width > 0 && c.height > 0,
    );
    const floorCanvas = renderSettledWorldFrame();
    const darkAtlas = bitmapsByUrl.get(ATLAS.url.dark)![0];

    showWorkspace('chat', false);
    expect(darkAtlas.closed).toBe(0);
    expect(floorCanvas.width).toBeGreaterThan(0);

    document.documentElement.dataset.theme = 'light';
    await flushMicrotasks();
    expect(darkAtlas.closed).toBe(1);
    expect(floorCanvas.width).toBe(0);
    expect(spriteCanvases.every(c => c.width === 0)).toBe(true);

    // Remounting decodes the new light theme cleanly.
    openWorld();
    await flushMicrotasks();
    const lightAtlas = bitmapsByUrl.get(ATLAS.url.light)![0];
    expect(lightAtlas).toBeDefined();
    expect(lightAtlas.closed).toBe(0);

    // Synchronous theme flip immediately before remounting also evicts the prior entry.
    showWorkspace('chat', false);
    document.documentElement.dataset.theme = 'dark';
    openWorld();
    expect(lightAtlas.closed).toBe(1);

    // Synchronous theme flip immediately before leaving #/world (before watchTheme fires)
    // evicts the stale entry instead of parking old-theme bitmaps under the new theme key.
    await flushMicrotasks();
    const darkAtlas2 = bitmapsByUrl.get(ATLAS.url.dark)!.at(-1)!;
    document.documentElement.dataset.theme = 'light';
    showWorkspace('chat', false);
    expect(darkAtlas2.closed).toBe(1);
  });

  it('evicts and disposes cached art and layers on non-persisted pagehide, keeping them on persisted pagehide', async () => {
    openWorld();
    await flushMicrotasks();
    const spriteCanvases = createdCanvases.filter(
      c => !c.classList.contains('evo-stage-canvas') && c.width > 0 && c.height > 0,
    );
    const floorCanvas = renderSettledWorldFrame();
    const darkAtlas = bitmapsByUrl.get(ATLAS.url.dark)![0];

    showWorkspace('chat', false);

    const persistedEvent = new Event('pagehide') as PageTransitionEvent;
    Object.defineProperty(persistedEvent, 'persisted', { value: true });
    window.dispatchEvent(persistedEvent);
    expect(darkAtlas.closed).toBe(0);
    expect(floorCanvas.width).toBeGreaterThan(0);

    const unloadEvent = new Event('pagehide') as PageTransitionEvent;
    Object.defineProperty(unloadEvent, 'persisted', { value: false });
    window.dispatchEvent(unloadEvent);
    expect(darkAtlas.closed).toBe(1);
    expect(floorCanvas.width).toBe(0);
    expect(spriteCanvases.every(c => c.width === 0)).toBe(true);
  });

  it('clears cached layer canvases when DPR changes while off #/world without re-decoding art', async () => {
    openWorld();
    await flushMicrotasks();
    const floorCanvas = renderSettledWorldFrame();
    const darkAtlas = bitmapsByUrl.get(ATLAS.url.dark)![0];
    const decodeCalls = (globalThis.createImageBitmap as ReturnType<typeof vi.fn>).mock.calls.length;

    showWorkspace('chat', false);
    setDpr(2);
    openWorld();
    expect(darkAtlas.closed).toBe(0);
    expect((globalThis.createImageBitmap as ReturnType<typeof vi.fn>).mock.calls.length).toBe(decodeCalls);
    expect(floorCanvas.width).toBe(0);
  });

  it('keeps direct createWorldArt and createSceneLayerStore disposal intact and removes dead sheetLayer', async () => {
    const art = createWorldArt(() => {});
    art.setTheme('dark');
    await flushMicrotasks();
    const bmp = art.atlas() as unknown as FakeBitmap;
    expect(bmp.closed).toBe(0);
    art.dispose();
    expect(bmp.closed).toBe(1);

    const layers = createSceneLayerStore();
    expect('sheetLayer' in layers).toBe(false);
    const canvas = document.createElement('canvas');
    const ctx = canvas.getContext('2d')!;
    layers.drawFloorLayer(
      ctx,
      { width: 200, height: 100 } as Parameters<typeof layers.drawFloorLayer>[1],
      'k|dark|true|10|',
      1,
      () => {},
    );
    const baked = createdCanvases.find(c => c.width === 200 && c.height === 100)!;
    expect(baked).toBeDefined();
    layers.clear();
    expect(baked.width).toBe(0);
    expect(baked.height).toBe(0);
  });

  it('parks and resumes the warm WorldLive instance across round trips and stops it on eviction or non-persisted pagehide', async () => {
    openWorld();
    expect(liveMocks.instances).toHaveLength(1);
    const first = liveMocks.instances[0];
    expect(first.start).toHaveBeenCalledTimes(1);
    expect(first.park).toHaveBeenCalledTimes(0);
    expect(first.stop).toHaveBeenCalledTimes(0);

    // Leaving #/world parks instead of stopping.
    showWorkspace('chat', false);
    expect(first.park).toHaveBeenCalledTimes(1);
    expect(first.stop).toHaveBeenCalledTimes(0);

    // Theme flip while parked does not destroy warm WorldLive.
    document.documentElement.dataset.theme = 'light';
    await flushMicrotasks();
    expect(first.stop).toHaveBeenCalledTimes(0);

    // Returning reuses and resumes the same WorldLive instance without calling start() again.
    openWorld();
    expect(liveMocks.instances).toHaveLength(1);
    expect(first.start).toHaveBeenCalledTimes(1);
    expect(first.resume).toHaveBeenCalledTimes(1);

    showWorkspace('chat', false);
    expect(first.park).toHaveBeenCalledTimes(2);
    expect(first.stop).toHaveBeenCalledTimes(0);

    // Persisted pagehide retains warm WorldLive; non-persisted pagehide stops it once.
    const persisted = new Event('pagehide') as PageTransitionEvent;
    Object.defineProperty(persisted, 'persisted', { value: true });
    window.dispatchEvent(persisted);
    expect(first.stop).toHaveBeenCalledTimes(0);

    const unload = new Event('pagehide') as PageTransitionEvent;
    Object.defineProperty(unload, 'persisted', { value: false });
    window.dispatchEvent(unload);
    expect(first.stop).toHaveBeenCalledTimes(1);

    // Subsequent openWorld creates a fresh instance; evictWarmWorldAssets stops it once even if disposed afterward.
    openWorld();
    expect(liveMocks.instances).toHaveLength(2);
    const second = liveMocks.instances[1];
    evictWarmWorldAssets();
    expect(second.stop).toHaveBeenCalledTimes(1);
    showWorkspace('chat', false);
    expect(second.stop).toHaveBeenCalledTimes(1);
  });

  it('caches resolved editionTier without caching failures and clears on evict, non-persisted pagehide, and reconnect', async () => {
    const reconnectListeners = new Set<() => void>();
    liveMocks.bindings.set('pushSubscribe', vi.fn());
    liveMocks.bindings.set('pushUnsubscribe', vi.fn());
    liveMocks.bindings.set('pushIsConnected', () => true);
    liveMocks.bindings.set('pushOnReconnect', (fn: () => void) => {
      reconnectListeners.add(fn);
      return () => { reconnectListeners.delete(fn); };
    });

    const settleEdition = async () => {
      await vi.dynamicImportSettled();
      await flushMicrotasks();
    };

    // Rejected read is never cached.
    liveMocks.setLicensingStatus(async () => { throw new Error('offline'); });
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(1);

    // Resolved tier is cached across round trips.
    showWorkspace('chat', false);
    liveMocks.setLicensingStatus(async () => ({ tier: 'pro' }));
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(2);
    expect(document.querySelector<HTMLElement>('[data-tier="pro"]')).not.toBeNull();

    showWorkspace('chat', false);
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(2);
    expect(document.querySelector<HTMLElement>('[data-tier="pro"]')).not.toBeNull();

    // evictWarmWorldAssets clears cached tier.
    showWorkspace('chat', false);
    evictWarmWorldAssets();
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(3);

    // Persisted pagehide keeps cached tier; non-persisted pagehide clears it.
    showWorkspace('chat', false);
    const persisted = new Event('pagehide') as PageTransitionEvent;
    Object.defineProperty(persisted, 'persisted', { value: true });
    window.dispatchEvent(persisted);
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(3);

    showWorkspace('chat', false);
    const unload = new Event('pagehide') as PageTransitionEvent;
    Object.defineProperty(unload, 'persisted', { value: false });
    window.dispatchEvent(unload);
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(4);

    // Push reconnect clears cached tier.
    showWorkspace('chat', false);
    for (const fn of [...reconnectListeners]) fn();
    openWorld();
    await settleEdition();
    expect(liveMocks.licensingStatus).toHaveBeenCalledTimes(5);
  });

  it('pre-warms ensureMarkdownVendors on dock(chat), swallows rejections, and skips dock(brief)', async () => {
    const flushDeferredPresence = vi.fn();
    const ensureMarkdownVendors = vi.fn(() => Promise.reject(new Error('offline')));
    liveMocks.bindings.set('flushDeferredPresence', flushDeferredPresence);
    liveMocks.bindings.set('ensureMarkdownVendors', ensureMarkdownVendors);

    openWorld();
    expect(liveMocks.lastShell).not.toBeNull();

    liveMocks.lastShell!.dock('brief');
    expect(ensureMarkdownVendors).not.toHaveBeenCalled();
    expect(flushDeferredPresence).not.toHaveBeenCalled();

    liveMocks.lastShell!.dock('chat');
    expect(flushDeferredPresence).toHaveBeenCalledTimes(1);
    expect(ensureMarkdownVendors).toHaveBeenCalledTimes(1);
    await flushMicrotasks();
  });

  it('lazily imports project endpoints only when a mutation callback is invoked', async () => {
    openWorld();
    expect(liveMocks.projectModuleLoads).toBe(0);

    await liveMocks.lastShell!.confirmDefault('coord-1', 'guid-1');
    expect(liveMocks.projectModuleLoads).toBe(1);
    expect(liveMocks.confirmOwnerQuestionDefault).toHaveBeenCalledWith({
      coordinatorId: 'coord-1',
      guidanceId: 'guid-1',
    });
  });
});
