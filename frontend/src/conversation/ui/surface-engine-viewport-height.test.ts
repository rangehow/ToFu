// @vitest-environment jsdom
/** Surface render prefers a cached positive viewport height over forcing clientHeight layout reads. */
import { afterEach, expect, it } from 'vitest';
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

function buildView(turnCount: number) {
  const state = createTurnState('conv');
  state.laneOrder.main = [];
  for (let index = 0; index < turnCount; index += 1) {
    const turnId = `turn-${index}`;
    state.turnsById[turnId] = {
      turnId,
      presentationId: turnId,
      runId: '',
      conversationId: 'conv',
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
