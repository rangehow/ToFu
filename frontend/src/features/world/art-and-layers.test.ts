// @vitest-environment jsdom
/** Unit specs for world art ImageBitmap disposal, fade-in floorLayer caching,
 *  and zero-resample/per-cell sprite sheet outlining. */
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createCamera } from '../office-game/engine/camera';
import { createWorldArt, type WorldArt } from './art';
import { ATLAS, CELL, PEOPLE } from './assets/manifest.generated';
import { createParticles } from './life';
import { projectOffice } from './model';
import { createSceneLayerStore } from './scene-layers';
import { createSceneRenderer } from './scene-renderer';
import { createSceneTargets } from './scene-targets';
import { settledBlend } from './tween';
import type { OfficeLayout } from './layout';
import type { SceneFrame } from '../office-game/engine/stage';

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

interface Deferred<T> {
  promise: Promise<T>;
  resolve(value: T): void;
  reject(reason?: unknown): void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

interface MockCanvasCtx {
  canvas: { width: number; height: number };
  globalAlpha: number;
  globalCompositeOperation: string;
  fillStyle: unknown;
  strokeStyle: unknown;
  lineWidth: number;
  font: string;
  textAlign: string;
  textBaseline: string;
  imageSmoothingEnabled: boolean;
  imageSmoothingQuality: ImageSmoothingQuality;
  drawCalls: Array<{ args: unknown[]; alpha: number }>;
  clearCalls: number;
  fillRectCalls: number;
  save: ReturnType<typeof vi.fn>;
  restore: ReturnType<typeof vi.fn>;
  setTransform: (a: number | { a: number; b: number; c: number; d: number; e: number; f: number }, b?: number, c?: number, d?: number, e?: number, f?: number) => void;
  getTransform: ReturnType<typeof vi.fn>;
  scale: ReturnType<typeof vi.fn>;
  translate: ReturnType<typeof vi.fn>;
  rotate: ReturnType<typeof vi.fn>;
  beginPath: ReturnType<typeof vi.fn>;
  closePath: ReturnType<typeof vi.fn>;
  moveTo: ReturnType<typeof vi.fn>;
  lineTo: ReturnType<typeof vi.fn>;
  arc: ReturnType<typeof vi.fn>;
  arcTo: ReturnType<typeof vi.fn>;
  ellipse: ReturnType<typeof vi.fn>;
  rect: ReturnType<typeof vi.fn>;
  quadraticCurveTo: ReturnType<typeof vi.fn>;
  clip: ReturnType<typeof vi.fn>;
  fill: ReturnType<typeof vi.fn>;
  stroke: ReturnType<typeof vi.fn>;
  setLineDash: ReturnType<typeof vi.fn>;
  fillText: ReturnType<typeof vi.fn>;
  measureText: ReturnType<typeof vi.fn>;
  createPattern: ReturnType<typeof vi.fn>;
  createLinearGradient: ReturnType<typeof vi.fn>;
  createRadialGradient: ReturnType<typeof vi.fn>;
  clearRect: ReturnType<typeof vi.fn>;
  fillRect: ReturnType<typeof vi.fn>;
  drawImage: ReturnType<typeof vi.fn>;
}

function installMockCanvases() {
  const created: Array<{ canvas: HTMLCanvasElement; ctx: MockCanvasCtx }> = [];
  const origCreate = document.createElement.bind(document);
  const makeCtx = (canvas: { width: number; height: number }): MockCanvasCtx => {
    let transform = { a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 };
    const grad = { addColorStop() {} };
    const ctx: MockCanvasCtx = {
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
      drawCalls: [],
      clearCalls: 0,
      fillRectCalls: 0,
      save: vi.fn(),
      restore: vi.fn(),
      setTransform: vi.fn((a: number | { a: number; b: number; c: number; d: number; e: number; f: number }, b?: number, c?: number, d?: number, e?: number, f?: number) => {
        if (typeof a === 'object' && a) transform = { ...a };
        else transform = { a, b: b ?? 0, c: c ?? 0, d: d ?? 1, e: e ?? 0, f: f ?? 0 };
      }),
      getTransform: vi.fn(() => ({ ...transform })),
      scale: vi.fn(),
      translate: vi.fn(),
      rotate: vi.fn(),
      beginPath: vi.fn(),
      closePath: vi.fn(),
      moveTo: vi.fn(),
      lineTo: vi.fn(),
      arc: vi.fn(),
      arcTo: vi.fn(),
      ellipse: vi.fn(),
      rect: vi.fn(),
      quadraticCurveTo: vi.fn(),
      clip: vi.fn(),
      fill: vi.fn(),
      stroke: vi.fn(),
      setLineDash: vi.fn(),
      fillText: vi.fn(),
      measureText: vi.fn(() => ({ width: 20 })),
      createPattern: vi.fn(() => ({ setTransform() {} })),
      createLinearGradient: vi.fn(() => grad),
      createRadialGradient: vi.fn(() => grad),
      clearRect: vi.fn(() => { ctx.clearCalls += 1; }),
      fillRect: vi.fn(() => { ctx.fillRectCalls += 1; }),
      drawImage: vi.fn((...args: unknown[]) => {
        ctx.drawCalls.push({ args, alpha: ctx.globalAlpha });
      }),
    };
    return ctx;
  };
  const spy = vi.spyOn(document, 'createElement').mockImplementation(((tagName: string, options?: ElementCreationOptions) => {
    const el = origCreate(tagName, options);
    if (tagName.toLowerCase() === 'canvas') {
      const canvas = el as HTMLCanvasElement;
      const ctx = makeCtx(canvas);
      vi.spyOn(canvas, 'getContext').mockReturnValue(ctx as unknown as CanvasRenderingContext2D);
      created.push({ canvas, ctx });
    }
    return el;
  }) as typeof document.createElement);
  return { created, makeCtx, restore: () => spy.mockRestore() };
}

function minimalLayout(): OfficeLayout {
  return {
    width: 400,
    height: 300,
    hall: { x: 0, y: 80, w: 400, h: 220 },
    door: { x: 200, y: 295, w: 40, h: 10 },
    owner: {
      room: { x: 20, y: 40, w: 160, h: 140 },
      desk: { x: 40, y: 100, w: 60, h: 30 },
      seat: { x: 70, y: 110, facing: 'down', desk: { x: 40, y: 100, w: 60, h: 30 } },
      tray: { x: 44, y: 104, w: 50, h: 20 },
      whiteboard: { x: 30, y: 48, w: 80, h: 40 },
      shelf: { x: 120, y: 48, w: 50, h: 24 },
      waiting: [{ x: 190, y: 120 }],
    },
    watchdog: null,
    commons: [],
    decor: [],
    zones: [],
  } as unknown as OfficeLayout;
}

async function flushMicrotasks(turns = 8) {
  for (let i = 0; i < turns; i += 1) await Promise.resolve();
}

describe('createWorldArt ImageBitmap lifecycle', () => {
  const origFetch = globalThis.fetch;
  const origCreateImageBitmap = globalThis.createImageBitmap;
  const origImage = globalThis.Image;

  afterEach(() => {
    globalThis.fetch = origFetch;
    globalThis.createImageBitmap = origCreateImageBitmap;
    globalThis.Image = origImage;
    vi.restoreAllMocks();
  });

  it('closes every evicted ImageBitmap on theme switch and closes remaining + late bitmaps on dispose', async () => {
    installMockCanvases();
    const bitmaps = new Map<string, FakeBitmap[]>();
    const pendingBlobs = new Map<string, Deferred<FakeBitmap>>();
    let deferLate = false;

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => ({
      ok: true,
      blob: async () => ({ url: String(input) }) as unknown as Blob,
    } as Response));

    globalThis.createImageBitmap = vi.fn(async (blob: ImageBitmapSource) => {
      const url = (blob as unknown as { url: string }).url;
      if (deferLate) {
        const d = deferred<FakeBitmap>();
        pendingBlobs.set(url, d);
        return d.promise as unknown as ImageBitmap;
      }
      const bmp = makeBitmap(320, 1800);
      const list = bitmaps.get(url) ?? [];
      list.push(bmp);
      bitmaps.set(url, list);
      return bmp as unknown as ImageBitmap;
    }) as unknown as typeof createImageBitmap;

    class StubImage {
      src = '';
      async decode() { return undefined; }
    }
    globalThis.Image = StubImage as unknown as typeof Image;

    const onLoad = vi.fn();
    const art = createWorldArt(onLoad);
    const darkSheet = PEOPLE.owner[0].url.dark;
    const lightSheet = PEOPLE.owner[0].url.light;

    art.setTheme('dark', [darkSheet]);
    await flushMicrotasks();
    expect(art.theme()).toBe('dark');
    const darkAtlasBmp = bitmaps.get(ATLAS.url.dark)![0];
    const darkSheetBmp = bitmaps.get(darkSheet)![0];
    expect(darkAtlasBmp.closed).toBe(0);
    expect(darkSheetBmp.closed).toBe(0);

    // Switch to light: dark bitmaps must stay open while light is still decoding.
    deferLate = true;
    art.setTheme('light', [lightSheet]);
    await flushMicrotasks();
    expect(art.theme()).toBe('dark');
    expect(darkAtlasBmp.closed).toBe(0);
    expect(darkSheetBmp.closed).toBe(0);

    const lightAtlasBmp = makeBitmap(512, 512);
    const lightSheetBmp = makeBitmap(320, 1800);
    pendingBlobs.get(ATLAS.url.light)!.resolve(lightAtlasBmp);
    pendingBlobs.get(lightSheet)!.resolve(lightSheetBmp);
    await flushMicrotasks();

    expect(art.theme()).toBe('light');
    expect(darkAtlasBmp.closed).toBe(1);
    expect(darkSheetBmp.closed).toBe(1);
    expect(lightAtlasBmp.closed).toBe(0);
    expect(lightSheetBmp.closed).toBe(0);
    expect(art.atlas()).toBe(lightAtlasBmp);

    // Start an extra sheet decode and dispose before it resolves.
    const extraSheet = PEOPLE.router[0].url.light;
    expect(art.sheet(extraSheet)).toBeNull();
    await flushMicrotasks();
    art.dispose();
    expect(lightAtlasBmp.closed).toBe(1);
    expect(lightSheetBmp.closed).toBe(1);
    expect(art.atlas()).toBeNull();
    expect(art.theme()).toBeNull();

    const lateBmp = makeBitmap(320, 1800);
    pendingBlobs.get(extraSheet)!.resolve(lateBmp);
    await flushMicrotasks();
    expect(lateBmp.closed).toBe(1);
  });

  it('re-decodes a previously evicted theme instead of returning a closed bitmap', async () => {
    installMockCanvases();
    const created: FakeBitmap[] = [];
    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => ({
      ok: true,
      blob: async () => ({ url: String(input) }) as unknown as Blob,
    } as Response));
    globalThis.createImageBitmap = vi.fn(async () => {
      const bmp = makeBitmap(320, 1800);
      created.push(bmp);
      return bmp as unknown as ImageBitmap;
    }) as unknown as typeof createImageBitmap;
    class StubImage { src = ''; async decode() { return undefined; } }
    globalThis.Image = StubImage as unknown as typeof Image;

    const art = createWorldArt(() => {});
    art.setTheme('dark');
    await flushMicrotasks();
    const firstDark = art.atlas() as unknown as FakeBitmap;
    expect(firstDark.closed).toBe(0);

    art.setTheme('light');
    await flushMicrotasks();
    expect(firstDark.closed).toBe(1);

    art.setTheme('dark');
    await flushMicrotasks();
    const secondDark = art.atlas() as unknown as FakeBitmap;
    expect(secondDark).not.toBe(firstDark);
    expect(secondDark.closed).toBe(0);
    art.dispose();
    expect(secondDark.closed).toBe(1);
  });
});

describe('scene-layers caching & sheetLayer/sheetCell outline optimization', () => {
  const origDOMMatrix = globalThis.DOMMatrix;

  afterEach(() => {
    globalThis.DOMMatrix = origDOMMatrix;
    vi.restoreAllMocks();
  });

  it('skips intermediate plain resample canvas in sheetLayer when scale === own, and resamples when scale < own', () => {
    const mock = installMockCanvases();
    const layers = createSceneLayerStore();
    const own = 2;
    const sheet = makeBitmap(CELL.w * CELL.columns * own, CELL.h * 15 * own) as unknown as CanvasImageSource & { width: number; height: number };

    // scale === own (level = 2): only the output layer canvas is allocated (no plain resample canvas).
    const atOwn = layers.sheetLayer('/assets/owner-1.light.webp', sheet, 2);
    expect(mock.created).toHaveLength(1);
    expect(atOwn).toBe(mock.created[0].canvas);
    // 8 outline offset draws + 1 foreground draw directly from `sheet`.
    expect(mock.created[0].ctx.drawCalls).toHaveLength(9);
    expect(mock.created[0].ctx.drawCalls.every(call => call.args[0] === sheet)).toBe(true);
    expect(mock.created[0].ctx.fillRectCalls).toBe(1);

    // Cache hit at same level allocates nothing.
    expect(layers.sheetLayer('/assets/owner-1.light.webp', sheet, 2)).toBe(atOwn);
    expect(mock.created).toHaveLength(1);

    // scale < own (level = 1): output layer + temporary plain resample canvas (2 canvases).
    mock.created.length = 0;
    const half = layers.sheetLayer('/assets/owner-1.light.webp', sheet, 1);
    expect(mock.created).toHaveLength(2);
    expect(half).toBe(mock.created[0].canvas);
    expect(mock.created[1].ctx.imageSmoothingQuality).toBe('high');
    expect(mock.created[1].ctx.drawCalls).toHaveLength(1);
    expect(mock.created[1].ctx.drawCalls[0].args[0]).toBe(sheet);
    // Temporary plain canvas is released after outlining.
    expect(mock.created[1].canvas.width).toBe(0);
    expect(mock.created[1].canvas.height).toBe(0);
    layers.clear();
  });

  it('outlines only the single requested cell in sheetCell and skips scratch when scale === own', () => {
    const mock = installMockCanvases();
    const layers = createSceneLayerStore();
    const own = 2;
    const sheet = makeBitmap(CELL.w * CELL.columns * own, CELL.h * 15 * own) as unknown as CanvasImageSource & { width: number; height: number };

    const cell = layers.sheetCell('/assets/owner-1.dark.webp', sheet, 2, 1, 3, 'dark');
    expect(mock.created).toHaveLength(1);
    expect(mock.created[0].canvas.width).toBe(CELL.w * 2);
    expect(mock.created[0].canvas.height).toBe(CELL.h * 2);
    expect(cell.sx).toBe(0);
    expect(cell.sy).toBe(0);
    expect(cell.scale).toBe(2);
    expect(mock.created[0].ctx.drawCalls).toHaveLength(9);
    expect(mock.created[0].ctx.drawCalls[0].args[0]).toBe(sheet);
    expect(mock.created[0].ctx.fillStyle).toBe('#f1e2c6');

    // Downsampled cells reuse a single shared scratch canvas.
    mock.created.length = 0;
    layers.sheetCell('/assets/owner-1.dark.webp', sheet, 1, 0, 0, 'dark');
    layers.sheetCell('/assets/owner-1.dark.webp', sheet, 1, 1, 0, 'dark');
    expect(mock.created).toHaveLength(3); // cell(0,0) + 1 shared scratch + cell(1,0)
    expect(mock.created[1].ctx.imageSmoothingQuality).toBe('medium');
    expect(mock.created[0].canvas.width).toBe(CELL.w);
    expect(mock.created[0].canvas.height).toBe(CELL.h);
    expect(mock.created[2].canvas.width).toBe(CELL.w);
    expect(mock.created[2].canvas.height).toBe(CELL.h);
    layers.clear();
  });

  it('bakes floorLayer once at opaque alpha and reuses it across reveal < 1 fade frames via globalAlpha', () => {
    globalThis.DOMMatrix = class {
      constructor(public values?: number[]) {}
    } as unknown as typeof DOMMatrix;
    const mock = installMockCanvases();
    const layers = createSceneLayerStore();
    const layout = minimalLayout();
    const office = projectOffice(0, [], { router: 'Router', watchdog: 'Watchdog', lead: n => n });
    const art = {
      setTheme() {}, theme: () => 'dark', atlas: () => null, sprite: () => null, sheet: () => null, dispose() {},
    } as unknown as WorldArt;
    const ports = {
      open() {}, wake() {}, camera: createCamera(400, 300), fontFamily: 'sans-serif', art,
      text: {
        ownerPlate: 'Owner', watchdogPlate: 'Watchdog', person: (p: { name: string }) => ({ label: p.name, state: '' }),
        document: () => 'Report', pile: () => '', board: () => '', trophy: () => '', trophyDetail: '',
        trophyMore: () => '', routine: () => '',
      },
    };
    const targets = createSceneTargets(ports, layers);
    const renderer = createSceneRenderer(ports, layers, targets, createParticles());
    const paintSpy = vi.spyOn(layers, 'paintFloor').mockImplementation(() => {});
    const mainCanvas = { width: 400, height: 300 };
    const mainCtx = mock.makeCtx(mainCanvas);
    const frame: SceneFrame = {
      ctx: mainCtx as unknown as CanvasRenderingContext2D,
      camera: ports.camera,
      painter: { hotspot() {}, marquee() {} } as unknown as SceneFrame['painter'],
      now: 100,
      pixel: 1,
      hover: '',
      focus: '',
      still: false,
      world() { mainCtx.setTransform(1, 0, 0, 1, 0, 0); },
      screen() { mainCtx.setTransform(1, 0, 0, 1, 0, 0); },
      project: p => p,
    };

    const baseState = {
      layout, office, blend: settledBlend(layout), moving: false, still: false, theme: 'dark' as const,
      shapeKey: '400x300|', teamColorsKey: '', actorsVersion: 1, reveal: 0.25, furniture: 1,
      selected: '', marqueeSelected: new Set<string>(), tip: { id: '', alpha: 0 },
      actors: new Map(), teamsByKey: new Map(), pending: new Set<string>(), landed: new Map(),
      drawnSheet: new Map(), sheetFade: new Map(), labelOf: (p: { name: string }) => p.name,
      onFocusObserved() {},
    };

    for (const reveal of [0.25, 0.5, 0.75, 1.0]) {
      renderer.draw(frame, { ...baseState, reveal });
    }

    expect(paintSpy).toHaveBeenCalledTimes(1);
    // Floor cache must be painted at opaque reveal=1 and furniture=1, never at the transient fade alpha.
    expect(paintSpy.mock.calls[0][8]).toBe(1);
    expect(paintSpy.mock.calls[0][9]).toBe(1);
    expect(layers.layerCounts().floor).toEqual({ builds: 1, hits: 3, direct: 0 });
    const floorCanvas = mock.created[0].canvas;
    const floorBlits = mainCtx.drawCalls.filter(c => c.args[0] === floorCanvas);
    expect(floorBlits.map(c => c.alpha)).toEqual([0.25, 0.5, 0.75, 1.0]);
    expect(mainCtx.globalAlpha).toBe(1);
    layers.clear();
  });

  it('caches transient furnitureLayer across furniture < 1 fade frames and releases it once settled', () => {
    globalThis.DOMMatrix = class {
      constructor(public values?: number[]) {}
    } as unknown as typeof DOMMatrix;
    const mock = installMockCanvases();
    const layers = createSceneLayerStore();
    const layout = minimalLayout();
    const office = projectOffice(0, [], { router: 'Router', watchdog: 'Watchdog', lead: n => n });
    const atlasBmp = makeBitmap(512, 512) as unknown as CanvasImageSource & { width: number; height: number };
    const art = {
      setTheme() {}, theme: () => 'dark', atlas: () => atlasBmp, sprite: () => null, sheet: () => null, dispose() {},
    } as unknown as WorldArt;
    const ports = {
      open() {}, wake() {}, camera: createCamera(400, 300), fontFamily: 'sans-serif', art,
      text: {
        ownerPlate: 'Owner', watchdogPlate: 'Watchdog', person: (p: { name: string }) => ({ label: p.name, state: '' }),
        document: () => 'Report', pile: () => '', board: () => '', trophy: () => '', trophyDetail: '',
        trophyMore: () => '', routine: () => '',
      },
    };
    const targets = createSceneTargets(ports, layers);
    const renderer = createSceneRenderer(ports, layers, targets, createParticles());
    const floorSpy = vi.spyOn(layers, 'paintFloor').mockImplementation(() => {});
    const furnSpy = vi.spyOn(layers, 'paintFloorFurniture').mockImplementation(() => {});
    const mainCtx = mock.makeCtx({ width: 400, height: 300 });
    const frame: SceneFrame = {
      ctx: mainCtx as unknown as CanvasRenderingContext2D,
      camera: ports.camera,
      painter: { hotspot() {}, marquee() {} } as unknown as SceneFrame['painter'],
      now: 100,
      pixel: 1,
      hover: '',
      focus: '',
      still: false,
      world() { mainCtx.setTransform(1, 0, 0, 1, 0, 0); },
      screen() { mainCtx.setTransform(1, 0, 0, 1, 0, 0); },
      project: p => p,
    };
    const baseState = {
      layout, office, blend: settledBlend(layout), moving: false, still: false, theme: 'dark' as const,
      shapeKey: '400x300|', teamColorsKey: '', actorsVersion: 1, reveal: 1, furniture: 0.2,
      selected: '', marqueeSelected: new Set<string>(), tip: { id: '', alpha: 0 },
      actors: new Map(), teamsByKey: new Map(), pending: new Set<string>(), landed: new Map(),
      drawnSheet: new Map(), sheetFade: new Map(), labelOf: (p: { name: string }) => p.name,
      onFocusObserved() {},
    };

    for (const furniture of [0.2, 0.5, 0.8]) {
      renderer.draw(frame, { ...baseState, furniture });
    }
    expect(floorSpy).toHaveBeenCalledTimes(1);
    expect(furnSpy).toHaveBeenCalledTimes(1);
    expect(layers.layerCounts().furniture).toEqual({ builds: 1, hits: 2, direct: 0 });
    const furnCanvas = mock.created[1].canvas;
    expect(furnCanvas.width).toBeGreaterThan(0);

    // Once furniture reaches 1 with matching floorBaseKey, furnitureLayer is blitted once onto floorLayer
    // and promoted to floorContentKey without repainting the floor from scratch, then released.
    const floorCtx = mock.created[0].ctx;
    renderer.draw(frame, { ...baseState, furniture: 1 });
    renderer.draw(frame, { ...baseState, furniture: 1 });
    expect(furnCanvas.width).toBe(0);
    expect(furnCanvas.height).toBe(0);
    expect(floorSpy).toHaveBeenCalledTimes(1);
    expect(floorCtx.drawCalls.filter(c => c.args[0] === furnCanvas)).toHaveLength(1);
    expect(floorCtx.drawCalls.find(c => c.args[0] === furnCanvas)?.alpha).toBe(1);
    expect(layers.layerCounts().floor).toEqual({ builds: 1, hits: 4, direct: 0 });

    // If the key changes on the frame furniture hits 1 (e.g. shapeKey/hour mismatch), fallback repaints floorLayer.
    renderer.draw(frame, { ...baseState, shapeKey: '500x300|', furniture: 1 });
    expect(floorSpy).toHaveBeenCalledTimes(2);
    expect(layers.layerCounts().floor.direct).toBe(0);
    layers.clear();
  });

  it('quantizes floorLayer rasterScale to the shared power-of-two layerLevel across continuous zoom steps', () => {
    const mock = installMockCanvases();
    const layers = createSceneLayerStore();
    const layout = minimalLayout();
    const mainCtx = mock.makeCtx({ width: 400, height: 300 });
    const paint = vi.fn();
    for (const scale of [1.25, 1.5625, 1.953125, 2.0]) {
      mainCtx.setTransform(scale, 0, 0, scale, 0, 0);
      layers.drawFloorLayer(mainCtx as unknown as CanvasRenderingContext2D, layout, 'k|dark|true|11|', scale, paint, 1);
    }
    expect(paint).toHaveBeenCalledTimes(1);
    expect(layers.layerCounts().floor).toEqual({ builds: 1, hits: 3, direct: 0 });
    expect(mock.created[0].canvas.width).toBe(layout.width * 2);
    layers.clear();
  });
});
