// @vitest-environment jsdom
/** Surface render prefers a cached positive viewport height over forcing clientHeight layout reads. */
import { afterEach, expect, it, vi } from 'vitest';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel } from '../presentation/conversation-view-model';
import { createConversationSurface } from './conversation-surface';

const cleanups: Array<() => void> = [];
afterEach(() => { cleanups.splice(0).reverse().forEach(dispose => dispose()); });

class FakeResizeObserver {
  static live: FakeResizeObserver[] = [];
  private readonly targets = new Set<Element>();
  constructor(private readonly callback: ResizeObserverCallback) { FakeResizeObserver.live.push(this); }
  observe(target: Element) { this.targets.add(target); }
  unobserve(target: Element) { this.targets.delete(target); }
  disconnect() { this.targets.clear(); }
  static deliver(height: number) {
    for (const observer of FakeResizeObserver.live) {
      if (observer.targets.size) observer.callback(
        [{ contentRect: { height } }] as unknown as ResizeObserverEntry[],
        observer as unknown as ResizeObserver,
      );
    }
  }
}

function buildView(turnCount: number, conversationId = 'conv') {
  const state = createTurnState(conversationId);
  state.laneOrder.main = [];
  for (let index = 0; index < turnCount; index += 1) {
    const turnId = `${conversationId}-turn-${index}`;
    state.turnsById[turnId] = {
      turnId,
      presentationId: turnId,
      runId: '',
      conversationId,
      laneId: 'main',
      ordinal: index + 1,
      actor: 'assistant',
      kind: 'reply',
      status: 'completed',
      currentAttemptId: null,
      projectionRevision: 1,
      createdAt: index + 1,
      updatedAt: index + 1,
      settlement: {},
      projection: { content: `Turn ${index}` },
    };
    state.laneOrder.main.push(turnId);
  }
  return selectConversationViewModel(state);
}

it('uses scrollAnchor.cachedClientHeight() when positive without reading scrollViewport.clientHeight, and falls back on null', () => {
  const viewport = document.createElement('div');
  const container = document.createElement('main');
  viewport.append(container);
  document.body.append(viewport);
  let clientHeightReads = 0;
  let cachedHeight: number | null = 800;
  Object.defineProperty(viewport, 'clientHeight', {
    configurable: true,
    get: () => { clientHeightReads += 1; return 1600; },
  });
  const surface = createConversationSurface(container, {
    scrollViewport: viewport,
    windowing: { maxTurns: 40 },
    scrollAnchor: {
      following: true,
      capture: () => null,
      restore: () => {},
      cachedClientHeight: () => cachedHeight,
    },
  });
  cleanups.push(() => { surface.dispose(); viewport.remove(); });

  // 800 / 160 * 2 = 10 turns; 1600 / 160 * 2 = 20 turns.
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(0);
  expect(surface.windowState.maxTurns).toBe(10);

  cachedHeight = null;
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(1);
  expect(surface.windowState.maxTurns).toBe(20);
});

it('reuses the owned viewport port cached ResizeObserver height across render and falls back after zero-height hide', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const prevWorkspace = document.body.dataset.workspace;
  document.body.dataset.workspace = 'world';
  const viewport = document.createElement('div');
  const container = document.createElement('main');
  viewport.append(container);
  document.body.append(viewport);
  let clientHeight = 0;
  let clientHeightReads = 0;
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => 2000 },
  });
  const surface = createConversationSurface(container, {
    scrollViewport: viewport,
    windowing: { maxTurns: 40 },
    viewport: { scheduleAfterLayout: () => () => {} },
  });
  cleanups.push(() => {
    surface.dispose();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
    if (prevWorkspace === undefined) delete document.body.dataset.workspace;
    else document.body.dataset.workspace = prevWorkspace;
  });

  // Constructed hidden under world -> zero clientHeight reads.
  expect(clientHeightReads).toBe(0);

  // Switching to chat reports height via ResizeObserver before render.
  document.body.dataset.workspace = 'chat';
  clientHeight = 1600;
  FakeResizeObserver.deliver(800);
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(0);
  expect(surface.windowState.maxTurns).toBe(10);

  // Hiding clears the cached height so a subsequent render falls back cleanly.
  FakeResizeObserver.deliver(0);
  expect(clientHeightReads).toBe(0);
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(1);
  expect(surface.windowState.maxTurns).toBe(20);
});

it('does not read scrollViewport.clientHeight when hidden by the world workspace and cachedClientHeight() is null', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const prevWorkspace = document.body.dataset.workspace;
  const prevDock = document.body.dataset.conversationDock;
  const prevLanding = document.documentElement.dataset.landing;
  document.body.dataset.workspace = 'world';
  delete document.body.dataset.conversationDock;
  delete document.documentElement.dataset.landing;
  const viewport = document.createElement('div');
  const container = document.createElement('main');
  viewport.append(container);
  document.body.append(viewport);
  let clientHeightReads = 0;
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return 1600; } },
    scrollHeight: { configurable: true, get: () => 2000 },
  });
  const surface = createConversationSurface(container, {
    scrollViewport: viewport,
    windowing: { maxTurns: 40 },
    viewport: { scheduleAfterLayout: () => () => {} },
  });
  cleanups.push(() => {
    surface.dispose();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
    if (prevWorkspace === undefined) delete document.body.dataset.workspace;
    else document.body.dataset.workspace = prevWorkspace;
    if (prevDock === undefined) delete document.body.dataset.conversationDock;
    else document.body.dataset.conversationDock = prevDock;
    if (prevLanding === undefined) delete document.documentElement.dataset.landing;
    else document.documentElement.dataset.landing = prevLanding;
  });

  // Initial render while hidden under data-workspace="world" returns 0 height (full maxTurns) without reading layout.
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(0);
  expect(surface.windowState.maxTurns).toBe(40);

  // Pre-paint data-landing="world" also avoids reading clientHeight with a null cachedClientHeight().
  delete document.body.dataset.workspace;
  document.documentElement.dataset.landing = 'world';
  const customContainer = document.createElement('main');
  viewport.append(customContainer);
  const customSurface = createConversationSurface(customContainer, {
    scrollViewport: viewport,
    windowing: { maxTurns: 40 },
    scrollAnchor: {
      following: true,
      capture: () => null,
      restore: () => {},
      cachedClientHeight: () => null,
    },
  });
  cleanups.push(() => customSurface.dispose());
  customSurface.render(buildView(25));
  expect(clientHeightReads).toBe(0);
  expect(customSurface.windowState.maxTurns).toBe(40);

  // Returning to chat, receiving a height, then hiding back to world (0-height RO) stays read-free.
  delete document.documentElement.dataset.landing;
  document.body.dataset.workspace = 'chat';
  FakeResizeObserver.deliver(800);
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(0);
  document.body.dataset.workspace = 'world';
  FakeResizeObserver.deliver(0);
  surface.render(buildView(25));
  expect(clientHeightReads).toBe(0);
  expect(surface.windowState.maxTurns).toBe(40);

  // Docked chat inside world is visible and reads clientHeight when uncached.
  document.body.dataset.conversationDock = 'chat';
  customSurface.render(buildView(25));
  expect(clientHeightReads).toBe(1);
  expect(customSurface.windowState.maxTurns).toBe(20);
});

it('defers followLatest on conversation switch without reading scrollHeight/scrollTop synchronously', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('div');
  const container = document.createElement('main');
  viewport.append(container);
  document.body.append(viewport);
  let scrollHeight = 1200;
  let scrollTop = 0;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  let scrollTopReads = 0;
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return 200; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => { scrollTopReads += 1; return scrollTop; },
      set: (value: number) => { scrollTop = value; },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    if (typeof options.top === 'number') scrollTop = options.top;
  }) as unknown as typeof viewport.scrollTo;
  const frames: Array<() => void> = [];
  const surface = createConversationSurface(container, {
    scrollViewport: viewport,
    windowing: { maxTurns: 40 },
    viewport: { scheduleAfterLayout: cb => { frames.push(cb); return () => {}; } },
  });
  cleanups.push(() => {
    surface.dispose();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });

  surface.render(buildView(5, 'conv-a'));
  while (frames.length) frames.shift()!();
  expect(scrollTop).toBe(1000);

  // Switching to conv-b while following must not force sync scrollHeight/clientHeight/scrollTop reads.
  scrollHeight = 2000;
  clientHeightReads = 0;
  scrollHeightReads = 0;
  scrollTopReads = 0;
  surface.render(buildView(5, 'conv-b'));
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollTop).toBe(1000);

  // Flushing post-layout pins to the new conversation's bottom.
  while (frames.length) frames.shift()!();
  expect(scrollTop).toBe(1800);

  // Custom anchor observes { force: true, defer: true } on switch, and { force: true } on explicit followLatest().
  const spyContainer = document.createElement('main');
  const followCalls: Array<unknown> = [];
  const spyFollow = vi.fn((_root: HTMLElement, opts?: { force?: boolean; defer?: boolean }) => {
    followCalls.push(opts);
  });
  const spySurface = createConversationSurface(spyContainer, {
    scrollAnchor: {
      following: false,
      capture: () => null,
      restore: () => {},
      followLatest: spyFollow,
    },
  });
  cleanups.push(() => spySurface.dispose());
  spySurface.render(buildView(2, 'conv-a'));
  expect(followCalls).toEqual([]);
  spySurface.render(buildView(2, 'conv-b'));
  expect(followCalls).toEqual([{ force: true, defer: true }]);
  spySurface.followLatest();
  expect(followCalls).toEqual([{ force: true, defer: true }, { force: true }]);
});
