// @vitest-environment jsdom
/** Reader intent must win over streaming, late layout and nested evidence. */
import { afterEach, expect, it, vi } from 'vitest';
import { createConversationViewportPort } from './conversation-viewport';

const cleanups: Array<() => void> = [];
afterEach(() => { cleanups.splice(0).reverse().forEach(dispose => dispose()); });

/** Delivers like the platform: after layout, before that frame paints. */
class FakeResizeObserver {
  static live: FakeResizeObserver[] = [];
  private readonly targets = new Set<Element>();
  constructor(private readonly callback: ResizeObserverCallback) { FakeResizeObserver.live.push(this); }
  observe(target: Element) { this.targets.add(target); }
  unobserve(target: Element) { this.targets.delete(target); }
  disconnect() { this.targets.clear(); }
  static deliver(entries: Array<{ contentRect: { height: number } }> = []) {
    for (const observer of FakeResizeObserver.live) {
      if (observer.targets.size) observer.callback(
        entries as unknown as ResizeObserverEntry[],
        observer as unknown as ResizeObserver,
      );
    }
  }
}

function fixture(cancel = () => {}) {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('main');
  const root = document.createElement('article');
  viewport.append(root); document.body.append(viewport);
  let height = 1000, top = 800, client = 200;
  const writes: string[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { get: () => client },
    scrollHeight: { get: () => height },
    scrollTop: { get: () => top, set: (value: number) => {
      writes.push(viewport.style.scrollBehavior);
      top = Math.max(0, Math.min(value, height - client));
    } },
  });
  const frames: Array<() => void> = [];
  const port = createConversationViewportPort(viewport, {
    // Deliberately adversarial: an already delivered callback cannot be recalled.
    scheduleAfterLayout: callback => { frames.push(callback); return cancel; },
  });
  cleanups.push(() => {
    port.dispose?.(); viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });
  return { viewport, root, port, writes, frames,
    grow: () => { height += 200; },
    /* A pane keeps its offset when it shrinks; layout clamps it when it grows. */
    resize: (value: number) => {
      client = value; top = Math.max(0, Math.min(top, height - client));
      FakeResizeObserver.deliver();
    },
    userScroll: (value: number) => { top = value; viewport.dispatchEvent(new Event('scroll')); },
    /* Script read layout inside a task: the platform clamps the offset of a
     * growing pane there and dispatches that scroll before observing the resize. */
    clamp: (value: number) => {
      client = value; top = Math.max(0, Math.min(top, height - client));
      viewport.dispatchEvent(new Event('scroll'));
    },
    /* One layout pass: the transcript reflows shorter (clamping the offset at the
     * old pane height), then chrome above it grows and shrinks the pane, which
     * keeps that offset. The scroll arrives before the resize is observed. */
    reflowAndShrink: (nextHeight: number, nextClient: number) => {
      height = nextHeight; top = Math.max(0, Math.min(top, height - client));
      client = nextClient;
      viewport.dispatchEvent(new Event('scroll'));
    },
    flush: () => { frames.splice(0).forEach(callback => callback()); },
  };
}

it('keeps a followed tail in view when the pane resizes, before that frame paints', () => {
  const f = fixture();
  f.port.followLatest?.(f.root);
  expect(f.viewport.scrollTop).toBe(800);
  // A composer notice rendered after the commit, or a strip mounted above
  // the transcript, shrinks the pane with no further layout write queued.
  f.resize(171);
  expect(f.viewport.scrollTop).toBe(829);
  expect(f.writes.every(value => value === 'auto')).toBe(true);
  // Layout clamps a growing pane; its delayed scroll event is not reader intent.
  f.resize(200);
  f.viewport.dispatchEvent(new Event('scroll'));
  expect(f.port.following).toBe(true);
  expect(f.viewport.scrollTop).toBe(800);
});

it('keeps following when the clamp of a pinned tail scrolls before the resize is observed', () => {
  const f = fixture();
  f.port.followLatest?.(f.root);
  f.resize(171);
  expect(f.viewport.scrollTop).toBe(829);
  // The clamped offset still sits at the physical bottom: geometry, not intent.
  f.clamp(200);
  expect(f.port.following).toBe(true);
  expect(f.viewport.scrollTop).toBe(800);
  f.grow(); f.port.followLatest?.(f.root, { force: false }); f.flush();
  expect(f.viewport.scrollTop).toBe(1000);
  // Leaving the physical bottom remains reader intent.
  f.userScroll(700);
  expect(f.port.following).toBe(false);
});

it('keeps following when a reflow clamp and a shrinking pane land in one frame', () => {
  const f = fixture();
  f.port.followLatest?.(f.root);
  expect(f.viewport.scrollTop).toBe(800);
  // A narrower window reflows the transcript while the strip above the pane grows:
  // the clamped offset lands 20 px above the new bottom, before the resize is observed.
  f.reflowAndShrink(900, 180);
  expect(f.viewport.scrollHeight - f.viewport.scrollTop - f.viewport.clientHeight).toBe(20);
  expect(f.port.following).toBe(true);
  FakeResizeObserver.deliver();
  expect(f.viewport.scrollTop).toBe(720);
  // A scrollbar drag changes no pane geometry, so it is still reader intent.
  f.userScroll(600);
  expect(f.port.following).toBe(false);
});

it('leaves a suspended reader in place when the pane resizes, and stops observing on disposal', () => {
  const f = fixture();
  f.userScroll(500);
  f.resize(171);
  expect(f.viewport.scrollTop).toBe(500);
  f.port.followLatest?.(f.root);
  f.port.dispose?.();
  f.resize(120);
  expect(f.viewport.scrollTop).toBe(829);
});

it('does not rearm follow during a small upward gesture inside the bottom threshold', () => {
  const f = fixture();
  f.port.followLatest?.(f.root);
  f.viewport.dispatchEvent(new WheelEvent('wheel', { deltaY: -10 }));
  f.userScroll(790);
  expect(f.port.following).toBe(false);
  f.grow(); f.flush();
  expect(f.viewport.scrollTop).toBe(790);
  f.userScroll(1000);
  expect(f.port.following).toBe(true);
});

it('keeps following while the reader scrolls the context card, not the transcript', () => {
  const f = fixture();
  const card = document.createElement('div');
  card.dataset.conversationPart = 'turn-context-card';
  const fact = document.createElement('span');
  card.append(fact); f.root.append(card);
  f.port.followLatest?.(f.root);
  fact.dispatchEvent(new WheelEvent('wheel', { deltaY: -10, bubbles: true }));
  expect(f.port.following).toBe(true);
  f.grow(); f.flush();
  expect(f.viewport.scrollTop).toBe(1000);
  // At the card's end the wheel moves the transcript; that movement suspends.
  f.userScroll(900);
  expect(f.port.following).toBe(false);
});

it('recognizes the first scrollbar move and keyboard intent before the next paint', () => {
  const f = fixture();
  f.userScroll(500);
  expect(f.port.following).toBe(false);
  f.port.followLatest?.(f.root);
  f.viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'PageUp', bubbles: true }));
  f.grow(); f.flush();
  expect(f.viewport.scrollTop).toBe(800);
  expect(f.port.following).toBe(false);
});

it('pins and restores instantly while preserving the exact authored scroll style', () => {
  const f = fixture();
  f.viewport.style.setProperty('scroll-behavior', 'smooth', 'important');
  f.port.followLatest?.(f.root); f.grow(); f.flush();
  expect(f.writes.every(value => value === 'auto')).toBe(true);
  expect(f.viewport.scrollTop).toBe(1000);
  expect(f.viewport.style.getPropertyValue('scroll-behavior')).toBe('smooth');
  expect(f.viewport.style.getPropertyPriority('scroll-behavior')).toBe('important');
});

it('fences every late delivery and scroll write after disposal', () => {
  const f = fixture();
  f.port.followLatest?.(f.root); f.port.dispose?.();
  f.grow(); f.flush(); f.port.followLatest?.(f.root);
  expect(f.viewport.scrollTop).toBe(800);
});

it('releases listeners and fences layout even when native cancellation throws', () => {
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  try {
    const f = fixture(() => { throw new Error('host has closed'); });
    f.port.followLatest?.(f.root);
    expect(() => f.port.dispose?.()).not.toThrow();
    f.grow(); f.flush();
    f.viewport.dispatchEvent(new WheelEvent('wheel', { deltaY: -10 }));
    expect(f.port.following).toBe(true); // Removed listener did not receive it.
    expect(f.viewport.scrollTop).toBe(800);
    expect(warning).toHaveBeenCalledTimes(1);
  } finally { warning.mockRestore(); }
});

it('falls back to the captured turn geometry when the reader block is retired', () => {
  const f = fixture();
  const turn = document.createElement('section'); turn.dataset.turnId = 'turn';
  const block = document.createElement('p'); block.dataset.blockId = 'block';
  turn.append(block); f.root.append(turn);
  f.viewport.getBoundingClientRect = () => ({ top: 0, bottom: 200 } as DOMRect);
  turn.getBoundingClientRect = () => ({ top: -20, bottom: 180 } as DOMRect);
  block.getBoundingClientRect = () => ({ top: 30, bottom: 90 } as DOMRect);
  f.userScroll(100);
  const snapshot = f.port.capture(f.root);
  expect(snapshot.anchorBlockId).toBe('block');
  block.remove(); f.port.restore(f.root, snapshot);
  expect(f.viewport.scrollTop).toBe(100);
});

function navigationFixture() {
  const f = fixture();
  f.viewport.getBoundingClientRect = () => ({ top: 0, bottom: 200 } as DOMRect);
  const positions = new Map([['older', 200], ['newer', 600]]);
  for (const [id] of positions) {
    const turn = document.createElement('section');
    turn.dataset.turnId = id;
    turn.getBoundingClientRect = () => ({
      top: positions.get(id)! - f.viewport.scrollTop,
      bottom: positions.get(id)! - f.viewport.scrollTop + 100,
    } as DOMRect);
    f.root.append(turn);
  }
  return { ...f, positions };
}

it('aligns a keyed Turn instantly and corrects one late layout through the same owner', () => {
  const f = navigationFixture();
  f.viewport.style.setProperty('scroll-behavior', 'smooth', 'important');
  const onScroll = vi.fn();
  expect(f.port.scrollToTurn?.(f.root, 'older', onScroll)).toBe(true);
  expect(f.viewport.scrollTop).toBe(200);
  expect(f.port.following).toBe(false);
  expect(onScroll).toHaveBeenCalledTimes(1);
  // A delayed native scroll event from our own write is not reader intent.
  f.viewport.dispatchEvent(new Event('scroll'));
  f.positions.set('older', 250); f.flush();
  expect(f.viewport.scrollTop).toBe(250);
  expect(onScroll).toHaveBeenCalledTimes(2);
  expect(f.writes).toEqual(['auto', 'auto']);
  expect(f.viewport.style.getPropertyValue('scroll-behavior')).toBe('smooth');
  expect(f.viewport.style.getPropertyPriority('scroll-behavior')).toBe('important');
});

it('does not redirect or suspend a viewport for an unavailable or foreign target', () => {
  const f = navigationFixture();
  expect(f.port.scrollToTurn?.(f.root, 'missing')).toBe(false);
  expect(f.port.scrollToTurn?.(document.createElement('article'), 'older')).toBe(false);
  expect(f.port.following).toBe(true);
  expect(f.writes).toEqual([]);
  expect(f.frames).toEqual([]);
});

it('supersedes a prior target without letting its already-delivered frame redirect the reader', () => {
  const f = navigationFixture();
  f.port.scrollToTurn?.(f.root, 'older');
  f.port.scrollToTurn?.(f.root, 'newer');
  f.positions.set('older', 250); f.positions.set('newer', 650);
  f.flush();
  expect(f.viewport.scrollTop).toBe(650);
  expect(f.writes).toHaveLength(3);
});

for (const gesture of ['wheel-up', 'wheel-down', 'PageUp', 'PageDown', 'touch', 'scrollbar'] as const) {
  it(`reader ${gesture} intent retires the deferred target correction`, () => {
    const f = navigationFixture();
    f.port.scrollToTurn?.(f.root, 'older');
    if (gesture.startsWith('wheel')) {
      f.viewport.dispatchEvent(new WheelEvent('wheel', {
        deltaY: gesture === 'wheel-up' ? -10 : 10,
      }));
    } else if (gesture === 'touch') {
      const event = new Event('touchstart');
      Object.defineProperty(event, 'touches', { value: { item: () => ({ clientY: 10 }) } });
      f.viewport.dispatchEvent(event);
    } else if (gesture === 'scrollbar') f.userScroll(220);
    else f.viewport.dispatchEvent(new KeyboardEvent('keydown', { key: gesture }));
    const readerTop = f.viewport.scrollTop;
    f.positions.set('older', 250); f.flush();
    expect(f.viewport.scrollTop).toBe(readerTop);
    expect(f.writes).toHaveLength(1);
  });
}

for (const end of ['latest', 'dispose', 'detach'] as const) {
  it(`${end} retires a queued target correction`, () => {
    const f = navigationFixture();
    f.port.scrollToTurn?.(f.root, 'older');
    if (end === 'latest') f.port.followLatest?.(f.root);
    else if (end === 'dispose') f.port.dispose?.();
    else f.root.remove();
    const settledTop = f.viewport.scrollTop;
    f.positions.set('older', 250); f.flush();
    expect(f.viewport.scrollTop).toBe(settledTop);
  });
}

it('trusts native scroll anchoring and corrects only what the browser left out of place', () => {
  const f = navigationFixture();
  for (let i = 0; i < 6; i += 1) f.grow();
  f.userScroll(100);
  const snapshot = f.port.capture(f.root);
  // Content was prepended above and the browser's anchoring moved the
  // viewport during layout; its own anchor lands 12px from this leaf.
  f.positions.set('older', 1212); f.viewport.scrollTop = 1100; f.writes.splice(0);
  f.port.restore(f.root, snapshot);
  expect(f.writes).toEqual([]);
  expect(f.viewport.scrollTop).toBe(1100);
  // An adjustment that still leaves the reader far away is corrected.
  f.positions.set('older', 1500);
  f.port.restore(f.root, snapshot);
  expect(f.viewport.scrollTop).toBe(1400);
  expect(f.writes).toEqual(['auto']);
});

it('skips a no-op anchor write but still corrects a real content shift instantly', () => {
  const f = navigationFixture();
  f.userScroll(100);
  const snapshot = f.port.capture(f.root);
  f.port.restore(f.root, snapshot);
  expect(f.writes).toEqual([]);
  f.positions.set('older', 225);
  f.port.restore(f.root, snapshot);
  expect(f.viewport.scrollTop).toBe(125);
  expect(f.writes).toEqual(['auto']);
});

for (const hasLogicalTail of [true, false]) {
  it(`a single scrollbar return cancels target correction and follows only a logical tail (${hasLogicalTail})`, () => {
    const f = navigationFixture();
    // A Surface excludes unmounted later content through this same port.
    const port = hasLogicalTail ? f.port : createConversationViewportPort(f.viewport, {
      canFollowLatest: () => false,
      scheduleAfterLayout: callback => { f.frames.push(callback); return () => {}; },
    });
    if (!hasLogicalTail) { f.port.dispose?.(); cleanups.push(() => port.dispose?.()); }
    port.scrollToTurn?.(f.root, 'older');
    f.userScroll(800);
    expect(port.following).toBe(hasLogicalTail);
    f.positions.set('older', 250); f.flush();
    expect(f.viewport.scrollTop).toBe(800);
    if (hasLogicalTail) {
      f.grow(); port.followLatest?.(f.root, { force: false }); f.flush();
      expect(f.viewport.scrollTop).toBe(1000);
    }
  });
}

it("aligns an ask_human target's own block, opens its folded disclosure and highlights it once", () => {
  const f = navigationFixture();
  const turn = f.root.querySelector<HTMLElement>('[data-turn-id="older"]')!;
  const fold = document.createElement('details');
  const question = document.createElement('div');
  question.dataset.guidanceId = 'hg_queue';
  question.getBoundingClientRect = () => ({ top: 260 - f.viewport.scrollTop, bottom: 320 - f.viewport.scrollTop } as DOMRect);
  fold.append(question); turn.append(fold);
  expect(f.port.scrollToTurn?.(f.root, 'older', undefined, { guidanceId: 'hg_queue' })).toBe(true);
  // The question, not the Turn's first line (200), reaches the top of the viewport.
  expect(f.viewport.scrollTop).toBe(260);
  expect(fold.open).toBe(true);
  expect(question.dataset.revealHighlight).toBe('question');
  question.dispatchEvent(new Event('animationend'));
  expect(question.dataset.revealHighlight).toBeUndefined();
  // An unknown question still lands on its Turn.
  expect(f.port.scrollToTurn?.(f.root, 'newer', undefined, { guidanceId: 'missing' })).toBe(true);
  expect(f.viewport.scrollTop).toBe(600);
});

it('uses native instant scrollTo without mutating viewport inline style when available', () => {
  const f = fixture();
  const scrollCalls: Array<ScrollToOptions> = [];
  let styleWrites = 0;
  f.viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
    if (typeof options.top === 'number') f.viewport.scrollTop = options.top;
  }) as unknown as typeof f.viewport.scrollTo;
  const origSetProp = f.viewport.style.setProperty.bind(f.viewport.style);
  f.viewport.style.setProperty = (...args: Parameters<CSSStyleDeclaration['setProperty']>) => {
    styleWrites += 1;
    return origSetProp(...args);
  };
  f.grow();
  f.port.followLatest?.(f.root, { force: true });
  f.flush();
  expect(scrollCalls).toEqual([{ top: 1000, behavior: 'instant' }]);
  expect(styleWrites).toBe(0);
  expect(f.viewport.scrollTop).toBe(1000);
});

it('defers scrollHeight/clientHeight reads during streaming followLatest({ force: false }) until post-layout flush', () => {
  const viewport = document.createElement('div');
  const root = document.createElement('div');
  viewport.append(root);
  document.body.append(viewport);
  let scrollHeight = 1000;
  const clientHeight = 200;
  let scrollTop = 0;
  let scrollHeightReads = 0;
  let clientHeightReads = 0;
  Object.defineProperty(viewport, 'scrollHeight', {
    configurable: true,
    get: () => { scrollHeightReads += 1; return scrollHeight; },
  });
  Object.defineProperty(viewport, 'clientHeight', {
    configurable: true,
    get: () => { clientHeightReads += 1; return clientHeight; },
  });
  Object.defineProperty(viewport, 'scrollTop', {
    configurable: true,
    get: () => scrollTop,
    set: (value: number) => {
      scrollTop = Math.max(0, Math.min(Math.max(0, scrollHeight - clientHeight), value));
    },
  });
  const frames: Array<() => void> = [];
  const port = createConversationViewportPort(viewport, {
    scheduleAfterLayout: (cb) => { frames.push(cb); return () => {}; },
  });
  cleanups.push(() => { port.dispose?.(); viewport.remove(); });
  const flush = () => { while (frames.length) frames.shift()!(); };

  port.followLatest?.(root, { force: true });
  flush();
  expect(viewport.scrollTop).toBe(800);

  // Streaming growth: followLatest({ force: false }) must NOT trigger a sync layout read.
  scrollHeight = 1200;
  scrollHeightReads = 0;
  clientHeightReads = 0;
  const snap = port.capture(root);
  port.restore(root, snap);
  port.followLatest?.(root, { force: false });
  expect(scrollHeightReads).toBe(0);
  expect(clientHeightReads).toBe(0);
  expect(viewport.scrollTop).toBe(800);

  // One post-layout flush pins to the new bottom.
  flush();
  expect(viewport.scrollTop).toBe(1000);
  expect(scrollHeightReads).toBe(1);
  expect(clientHeightReads).toBe(1);

  // Explicit force: true still pins immediately.
  scrollHeight = 1400;
  scrollHeightReads = 0;
  port.followLatest?.(root, { force: true });
  expect(viewport.scrollTop).toBe(1200);
  expect(scrollHeightReads).toBeGreaterThan(0);
});

it('ignores zero-height ResizeObserver entries without reading layout or scrolling', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('div');
  document.body.append(viewport);
  let clientHeight = 400;
  let scrollHeight = 1200;
  let scrollTop = 800;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  let scrollTopReads = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => { scrollTopReads += 1; return scrollTop; },
      set: (value: number) => { scrollTop = value; },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
  }) as unknown as typeof viewport.scrollTo;
  const port = createConversationViewportPort(viewport, {
    scheduleAfterLayout: () => () => {},
  });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });

  expect(port.cachedClientHeight?.()).toBe(400);
  clientHeight = 0;
  scrollHeight = 0;
  scrollTop = 0;
  clientHeightReads = 0;
  scrollHeightReads = 0;
  scrollTopReads = 0;

  FakeResizeObserver.deliver([{ contentRect: { height: 0 } }]);

  expect(port.cachedClientHeight?.()).toBeNull();
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollCalls).toEqual([]);
});

it('pins to maxTop from positive ResizeObserver entries without re-reading clientHeight or post-write scrollTop', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('div');
  const root = document.createElement('div');
  viewport.append(root);
  document.body.append(viewport);
  let scrollHeight = 1400;
  let scrollTop = 200;
  let clientHeightReads = 0;
  let wroteScrollTo = false;
  let postWriteScrollTopReads = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return 999; } },
    scrollHeight: { configurable: true, get: () => scrollHeight },
    scrollTop: {
      configurable: true,
      get: () => {
        if (wroteScrollTo) postWriteScrollTopReads += 1;
        return scrollTop;
      },
      set: (value: number) => { scrollTop = value; },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
    wroteScrollTo = true;
    if (typeof options.top === 'number') scrollTop = Math.max(0, options.top);
  }) as unknown as typeof viewport.scrollTo;
  const port = createConversationViewportPort(viewport, {
    scheduleAfterLayout: () => () => {},
  });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });

  clientHeightReads = 0;
  FakeResizeObserver.deliver([{ contentRect: { height: 500 } }]);

  expect(port.cachedClientHeight?.()).toBe(500);
  expect(clientHeightReads).toBe(0);
  expect(scrollCalls).toEqual([{ top: 900, behavior: 'instant' }]);
  expect(postWriteScrollTopReads).toBe(0);
  expect(scrollTop).toBe(900);

  // Already within 0.5px of maxTop on a changed height skips scrollTo cleanly.
  scrollCalls.length = 0;
  wroteScrollTo = false;
  scrollTop = 909.6;
  FakeResizeObserver.deliver([{ contentRect: { height: 490 } }]);
  expect(scrollCalls).toEqual([]);
  expect(clientHeightReads).toBe(0);

  // When content is shorter than the viewport, maxTop clamps to 0.
  scrollHeight = 300;
  scrollCalls.length = 0;
  wroteScrollTo = false;
  FakeResizeObserver.deliver([{ contentRect: { height: 480 } }]);
  expect(scrollCalls).toEqual([{ top: 0, behavior: 'instant' }]);
  expect(postWriteScrollTopReads).toBe(0);
  expect(clientHeightReads).toBe(0);

  // Empty-entry ResizeObserver fallback still reads clientHeight and pins cleanly.
  scrollHeight = 1600;
  scrollTop = 100;
  scrollCalls.length = 0;
  wroteScrollTo = false;
  FakeResizeObserver.deliver([]);
  expect(clientHeightReads).toBe(1);
  expect(port.cachedClientHeight?.()).toBe(999);
  expect(scrollCalls).toEqual([{ top: 601, behavior: 'instant' }]);
  expect(postWriteScrollTopReads).toBe(0);

  // Delayed native scroll event matching our written maxTop preserves follow.
  viewport.dispatchEvent(new Event('scroll'));
  expect(port.following).toBe(true);
});

it('skips eager scrollTop/clientHeight reads at construction while hidden under the world workspace', () => {
  const prevWorkspace = document.body.dataset.workspace;
  const prevDock = document.body.dataset.conversationDock;
  const prevLanding = document.documentElement.dataset.landing;
  const viewport = document.createElement('div');
  document.body.append(viewport);
  let clientHeightReads = 0;
  let scrollTopReads = 0;
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return 480; } },
    scrollTop: { configurable: true, get: () => { scrollTopReads += 1; return 120; }, set: () => {} },
  });
  cleanups.push(() => {
    viewport.remove();
    if (prevWorkspace === undefined) delete document.body.dataset.workspace;
    else document.body.dataset.workspace = prevWorkspace;
    if (prevDock === undefined) delete document.body.dataset.conversationDock;
    else document.body.dataset.conversationDock = prevDock;
    if (prevLanding === undefined) delete document.documentElement.dataset.landing;
    else document.documentElement.dataset.landing = prevLanding;
  });

  document.body.dataset.workspace = 'world';
  delete document.body.dataset.conversationDock;
  const hiddenPort = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => hiddenPort.dispose?.());
  expect(clientHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(hiddenPort.cachedClientHeight?.()).toBeNull();

  // Pre-paint html[data-landing="world"] without data-workspace also hides classic chat.
  delete document.body.dataset.workspace;
  document.documentElement.dataset.landing = 'world';
  const landingPort = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => landingPort.dispose?.());
  expect(clientHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(landingPort.cachedClientHeight?.()).toBeNull();

  // Docked chat inside world IS visible and reads initial geometry normally.
  document.body.dataset.workspace = 'world';
  document.body.dataset.conversationDock = 'chat';
  const dockedPort = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => dockedPort.dispose?.());
  expect(clientHeightReads).toBe(1);
  expect(scrollTopReads).toBe(1);
  expect(dockedPort.cachedClientHeight?.()).toBe(480);
});

it('capture() returns cached lastScrollTop without reading viewport.scrollTop while following', () => {
  const viewport = document.createElement('div');
  const root = document.createElement('div');
  viewport.append(root);
  document.body.append(viewport);
  let scrollTop = 600;
  let scrollTopReads = 0;
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => 200 },
    scrollHeight: { configurable: true, get: () => 1000 },
    scrollTop: {
      configurable: true,
      get: () => { scrollTopReads += 1; return scrollTop; },
      set: (value: number) => { scrollTop = value; },
    },
  });
  const port = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => { port.dispose?.(); viewport.remove(); });

  scrollTopReads = 0;
  expect(port.capture(root)).toEqual({ following: true, scrollTop: 600 });
  expect(scrollTopReads).toBe(0);

  port.suspendFollow?.();
  scrollTop = 250;
  scrollTopReads = 0;
  const suspended = port.capture(root);
  expect(suspended.following).toBe(false);
  expect(suspended.scrollTop).toBe(250);
  expect(scrollTopReads).toBe(1);
});

it('paneResize skips layout reads and scrollTo when rawHeight is unchanged, and pins on actual changes including 0 to positive', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('div');
  document.body.append(viewport);
  let scrollHeight = 1400;
  let scrollTop = 200;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  let scrollTopReads = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return 500; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => { scrollTopReads += 1; return scrollTop; },
      set: (value: number) => { scrollTop = value; },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
    if (typeof options.top === 'number') scrollTop = options.top;
  }) as unknown as typeof viewport.scrollTo;
  const port = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });

  clientHeightReads = 0;
  scrollHeightReads = 0;
  scrollTopReads = 0;
  // Initial RO delivery matching constructor clientHeight (500) skips writeBottom.
  FakeResizeObserver.deliver([{ contentRect: { height: 500 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollCalls).toEqual([]);
  expect(port.cachedClientHeight?.()).toBe(500);

  // Actual height change (500 -> 450) pins synchronously.
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(1);
  expect(scrollCalls).toEqual([{ top: 950, behavior: 'instant' }]);

  // Repeated unchanged height (450 -> 450) does not read scrollHeight/scrollTop or scrollTo.
  scrollTop = 100;
  scrollHeightReads = 0;
  scrollTopReads = 0;
  scrollCalls.length = 0;
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollCalls).toEqual([]);

  // Hiding (450 -> 0) clears cached height, and showing (0 -> 450) pins synchronously.
  FakeResizeObserver.deliver([{ contentRect: { height: 0 } }]);
  expect(port.cachedClientHeight?.()).toBeNull();
  expect(scrollHeightReads).toBe(0);
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(scrollHeightReads).toBe(1);
  expect(scrollCalls).toEqual([{ top: 950, behavior: 'instant' }]);
});

it('paneResize still pins when a reflow-and-shrink scroll precedes the matching ResizeObserver entry', () => {
  const f = fixture();
  f.port.followLatest?.(f.root);
  expect(f.viewport.scrollTop).toBe(800);
  f.reflowAndShrink(900, 180);
  expect(f.port.following).toBe(true);
  FakeResizeObserver.deliver([{ contentRect: { height: 180 } }]);
  expect(f.viewport.scrollTop).toBe(720);
  expect(f.port.following).toBe(true);
});

it('followLatest({ force: true, defer: true }) resets following and cancels prior layout without sync reads, then pins after layout', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('main');
  const root = document.createElement('article');
  const turn = document.createElement('section');
  turn.dataset.turnId = 'older';
  root.append(turn);
  viewport.append(root);
  document.body.append(viewport);
  let scrollHeight = 1400;
  const clientHeight = 200;
  let scrollTop = 800;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  let scrollTopReads = 0;
  let scrollTopWrites = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => { scrollTopReads += 1; return scrollTop; },
      set: (value: number) => { scrollTopWrites += 1; scrollTop = Math.max(0, Math.min(value, scrollHeight - clientHeight)); },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
    if (typeof options.top === 'number') scrollTop = Math.max(0, Math.min(options.top, scrollHeight - clientHeight));
  }) as unknown as typeof viewport.scrollTo;
  viewport.getBoundingClientRect = () => ({ top: 0, bottom: 200 } as DOMRect);
  turn.getBoundingClientRect = () => ({ top: 150 - scrollTop, bottom: 250 - scrollTop } as DOMRect);
  const frames: Array<() => void> = [];
  const cancels: Array<ReturnType<typeof vi.fn>> = [];
  const port = createConversationViewportPort(viewport, {
    scheduleAfterLayout: (cb) => {
      frames.push(cb);
      const cancel = vi.fn();
      cancels.push(cancel);
      return cancel;
    },
  });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });

  // Queue a scrollToTurn correction so following is false with a pending layout callback.
  expect(port.scrollToTurn?.(root, 'older')).toBe(true);
  expect(port.following).toBe(false);
  expect(scrollTop).toBe(150);
  expect(frames).toHaveLength(1);

  scrollHeight = 2000;
  clientHeightReads = 0;
  scrollHeightReads = 0;
  scrollTopReads = 0;
  scrollTopWrites = 0;
  scrollCalls.length = 0;

  port.followLatest?.(root, { force: true, defer: true });

  expect(port.following).toBe(true);
  expect(cancels[0]).toHaveBeenCalledTimes(1);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollTopWrites).toBe(0);
  expect(scrollCalls).toEqual([]);
  expect(scrollTop).toBe(150);

  // Even when the cancelled scrollToTurn callback still fires adversarially, it is fenced and deferred follow wins.
  turn.getBoundingClientRect = () => ({ top: 250 - scrollTop, bottom: 350 - scrollTop } as DOMRect);
  frames.splice(0).forEach(cb => cb());
  expect(scrollTop).toBe(1800);
  expect(scrollCalls).toEqual([{ top: 1800, behavior: 'instant' }]);

  // Default followLatest() and { force: true } remain synchronous.
  scrollHeight = 2400;
  scrollCalls.length = 0;
  port.followLatest?.(root, { force: true });
  expect(scrollTop).toBe(2200);
  expect(scrollCalls).toEqual([{ top: 2200, behavior: 'instant' }]);
});

it('followLatest({ force: true, defer: true }) cancels cleanly on dispose and on upward reader gestures', () => {
  for (const interruption of ['dispose', 'wheel-up', 'PageUp', 'touch-up', 'scroll-up'] as const) {
    const cancel = vi.fn();
    const f = fixture(cancel);
    f.userScroll(500);
    expect(f.port.following).toBe(false);
    f.grow();

    f.port.followLatest?.(f.root, { force: true, defer: true });
    expect(f.port.following).toBe(true);
    expect(f.viewport.scrollTop).toBe(500);

    let expectedTop = 500;
    if (interruption === 'dispose') {
      f.port.dispose?.();
    } else if (interruption === 'wheel-up') {
      f.viewport.dispatchEvent(new WheelEvent('wheel', { deltaY: -12 }));
    } else if (interruption === 'PageUp') {
      f.viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'PageUp', bubbles: true }));
    } else if (interruption === 'touch-up') {
      const start = new Event('touchstart');
      Object.defineProperty(start, 'touches', { value: { item: () => ({ clientY: 100 }) } });
      const move = new Event('touchmove');
      Object.defineProperty(move, 'touches', { value: { item: () => ({ clientY: 120 }) } });
      f.viewport.dispatchEvent(start);
      f.viewport.dispatchEvent(move);
    } else {
      expectedTop = 300;
      f.userScroll(300);
    }

    expect(cancel).toHaveBeenCalledTimes(1);
    if (interruption !== 'dispose') expect(f.port.following).toBe(false);
    f.flush();
    expect(f.viewport.scrollTop).toBe(expectedTop);
    cleanups.pop()!();
  }
});

it('paneResize cancels a queued followLatest frame after pinning synchronously on entry and fallback paths', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const viewport = document.createElement('main');
  const root = document.createElement('article');
  viewport.append(root);
  document.body.append(viewport);
  let scrollHeight = 1400;
  let clientHeight = 500;
  let scrollTop = 200;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  let canFollow = true;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => scrollTop,
      set: (value: number) => { scrollTop = Math.max(0, value); },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
    if (typeof options.top === 'number') scrollTop = Math.max(0, options.top);
  }) as unknown as typeof viewport.scrollTo;
  const frames: Array<() => void> = [];
  const cancels: Array<ReturnType<typeof vi.fn>> = [];
  const port = createConversationViewportPort(viewport, {
    canFollowLatest: () => canFollow,
    scheduleAfterLayout: (cb) => {
      frames.push(cb);
      const cancel = vi.fn();
      cancels.push(cancel);
      return cancel;
    },
  });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  });

  // Positive-entry resize pins synchronously and cancels the queued followLatest frame.
  port.followLatest?.(root, { force: false });
  expect(cancels).toHaveLength(1);
  expect(cancels[0]).not.toHaveBeenCalled();
  clientHeightReads = 0;
  scrollHeightReads = 0;
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(scrollCalls).toEqual([{ top: 950, behavior: 'instant' }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(1);
  expect(cancels[0]).toHaveBeenCalledTimes(1);

  // Even an adversarial flush of the cancelled frame performs no second writeBottom().
  scrollCalls.length = 0;
  scrollHeightReads = 0;
  clientHeightReads = 0;
  frames.splice(0).forEach(cb => cb());
  expect(scrollHeightReads).toBe(0);
  expect(clientHeightReads).toBe(0);
  expect(scrollCalls).toEqual([]);

  // An unchanged-height resize does not pin and leaves a queued followLatest frame alive.
  scrollHeight = 1600;
  port.followLatest?.(root, { force: false });
  expect(cancels).toHaveLength(2);
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(cancels[1]).not.toHaveBeenCalled();
  clientHeight = 450;
  frames.splice(0).forEach(cb => cb());
  expect(scrollCalls).toEqual([{ top: 1150, behavior: 'instant' }]);

  // Empty-entry fallback resize also cancels a queued followLatest frame after pinning.
  scrollHeight = 1800;
  clientHeight = 420;
  scrollCalls.length = 0;
  port.followLatest?.(root, { force: false });
  expect(cancels).toHaveLength(3);
  clientHeightReads = 0;
  scrollHeightReads = 0;
  FakeResizeObserver.deliver([]);
  expect(clientHeightReads).toBe(1);
  expect(scrollHeightReads).toBe(1);
  expect(scrollCalls).toEqual([{ top: 1380, behavior: 'instant' }]);
  expect(cancels[2]).toHaveBeenCalledTimes(1);
  scrollCalls.length = 0;
  scrollHeightReads = 0;
  clientHeightReads = 0;
  frames.splice(0).forEach(cb => cb());
  expect(scrollHeightReads).toBe(0);
  expect(clientHeightReads).toBe(0);
  expect(scrollCalls).toEqual([]);

  // When canFollowLatest blocks resize pinning, the queued frame is preserved.
  canFollow = false;
  scrollHeight = 2000;
  port.followLatest?.(root, { force: true, defer: true });
  expect(cancels).toHaveLength(4);
  FakeResizeObserver.deliver([{ contentRect: { height: 400 } }]);
  expect(cancels[3]).not.toHaveBeenCalled();
  expect(scrollCalls).toEqual([]);
});

it('paneResize leaves a queued scrollToTurn layout correction intact', () => {
  const cancel = vi.fn();
  const f = fixture(cancel);
  f.viewport.getBoundingClientRect = () => ({ top: 0, bottom: 200 } as DOMRect);
  let olderTop = 200;
  const turn = document.createElement('section');
  turn.dataset.turnId = 'older';
  turn.getBoundingClientRect = () => ({
    top: olderTop - f.viewport.scrollTop,
    bottom: olderTop - f.viewport.scrollTop + 100,
  } as DOMRect);
  f.root.append(turn);

  expect(f.port.scrollToTurn?.(f.root, 'older')).toBe(true);
  expect(f.port.following).toBe(false);
  expect(f.viewport.scrollTop).toBe(200);

  FakeResizeObserver.deliver([{ contentRect: { height: 180 } }]);
  expect(cancel).not.toHaveBeenCalled();
  expect(f.viewport.scrollTop).toBe(200);

  olderTop = 260;
  f.flush();
  expect(f.viewport.scrollTop).toBe(260);
});

it('skips writeBottom layout reads and writes while hidden by world workspace and re-pins on same-height reveal', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const prevWorkspace = document.body.dataset.workspace;
  const prevDock = document.body.dataset.conversationDock;
  const prevLanding = document.documentElement.dataset.landing;
  const prevHash = window.location.hash;
  document.body.dataset.workspace = 'chat';
  delete document.body.dataset.conversationDock;

  const viewport = document.createElement('main');
  const root = document.createElement('article');
  viewport.append(root);
  document.body.append(viewport);
  let clientHeight = 400;
  let scrollHeight = 1000;
  let scrollTop = 600;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  let scrollTopReads = 0;
  let scrollTopWrites = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => { scrollTopReads += 1; return scrollTop; },
      set: (value: number) => { scrollTopWrites += 1; scrollTop = value; },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    scrollCalls.push(options);
    if (typeof options.top === 'number') scrollTop = options.top;
  }) as unknown as typeof viewport.scrollTo;
  const frames: Array<() => void> = [];
  const cancels: Array<ReturnType<typeof vi.fn>> = [];
  const port = createConversationViewportPort(viewport, {
    scheduleAfterLayout: (cb) => {
      frames.push(cb);
      const cancel = vi.fn();
      cancels.push(cancel);
      return cancel;
    },
  });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    FakeResizeObserver.live = [];
    delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
    if (prevWorkspace === undefined) delete document.body.dataset.workspace;
    else document.body.dataset.workspace = prevWorkspace;
    if (prevDock === undefined) delete document.body.dataset.conversationDock;
    else document.body.dataset.conversationDock = prevDock;
    if (prevLanding === undefined) delete document.documentElement.dataset.landing;
    else document.documentElement.dataset.landing = prevLanding;
    window.location.hash = prevHash;
  });

  const resetCounters = () => {
    clientHeightReads = 0;
    scrollHeightReads = 0;
    scrollTopReads = 0;
    scrollTopWrites = 0;
    scrollCalls.length = 0;
  };

  // Deferred followLatest firing after #/world hides classic chat must not read layout or scroll to 0.
  port.followLatest?.(root, { force: false });
  document.body.dataset.workspace = 'world';
  clientHeight = 0;
  scrollHeight = 0;
  resetCounters();
  frames.splice(0).forEach(cb => cb());
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollTopWrites).toBe(0);
  expect(scrollCalls).toEqual([]);
  expect(scrollTop).toBe(600);

  // Returning to chat at the exact previous height (without an intervening 0 entry) still re-pins via needsResizePin.
  document.body.dataset.workspace = 'chat';
  clientHeight = 400;
  scrollHeight = 1400;
  resetCounters();
  FakeResizeObserver.deliver([{ contentRect: { height: 400 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollCalls).toEqual([{ top: 1000, behavior: 'instant' }]);
  expect(scrollTop).toBe(1000);

  // Once re-pinned, a repeated unchanged-height delivery stays a zero-read no-op.
  scrollTop = 200;
  resetCounters();
  FakeResizeObserver.deliver([{ contentRect: { height: 400 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollCalls).toEqual([]);

  // A stale positive-height resize while hidden also skips layout reads, keeps a queued follow frame, and re-pins on reveal.
  document.body.dataset.workspace = 'world';
  clientHeight = 0;
  scrollHeight = 0;
  port.followLatest?.(root, { force: false });
  const pendingCancel = cancels.at(-1)!;
  resetCounters();
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(0);
  expect(scrollTopReads).toBe(0);
  expect(scrollTopWrites).toBe(0);
  expect(scrollCalls).toEqual([]);
  expect(pendingCancel).not.toHaveBeenCalled();

  document.body.dataset.workspace = 'chat';
  clientHeight = 450;
  scrollHeight = 1600;
  resetCounters();
  FakeResizeObserver.deliver([{ contentRect: { height: 450 } }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollCalls).toEqual([{ top: 1150, behavior: 'instant' }]);
  expect(pendingCancel).toHaveBeenCalledTimes(1);

  // Docked chat inside world workspace remains visible and pins normally.
  document.body.dataset.workspace = 'world';
  document.body.dataset.conversationDock = 'chat';
  scrollHeight = 1800;
  resetCounters();
  port.followLatest?.(root, { force: false });
  frames.splice(0).forEach(cb => cb());
  expect(scrollCalls).toEqual([{ top: 1350, behavior: 'instant' }]);
});

it('scrollToTurn clamps before writeTopInstantly and never reads scrollTop back after writing', () => {
  const viewport = document.createElement('main');
  const root = document.createElement('article');
  const turn = document.createElement('section');
  turn.dataset.turnId = 'near-end';
  root.append(turn);
  viewport.append(root);
  document.body.append(viewport);
  let scrollHeight = 1000;
  let clientHeight = 200;
  let scrollTop = 100;
  let turnTop = 950;
  let wrote = false;
  let postWriteScrollTopReads = 0;
  let scrollHeightReads = 0;
  let clientHeightReads = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => {
        if (wrote) postWriteScrollTopReads += 1;
        return scrollTop;
      },
      set: (value: number) => {
        wrote = true;
        scrollTop = Math.max(0, Math.min(value, Math.max(0, scrollHeight - clientHeight)));
      },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    wrote = true;
    scrollCalls.push(options);
    if (typeof options.top === 'number') {
      scrollTop = Math.max(0, Math.min(options.top, Math.max(0, scrollHeight - clientHeight)));
    }
  }) as unknown as typeof viewport.scrollTo;
  viewport.getBoundingClientRect = () => ({ top: 0, bottom: clientHeight } as DOMRect);
  turn.getBoundingClientRect = () => ({ top: turnTop - scrollTop, bottom: turnTop - scrollTop + 100 } as DOMRect);
  const frames: Array<() => void> = [];
  const port = createConversationViewportPort(viewport, {
    scheduleAfterLayout: (cb) => { frames.push(cb); return () => {}; },
  });
  cleanups.push(() => { port.dispose?.(); viewport.remove(); });

  clientHeightReads = 0;
  scrollHeightReads = 0;
  wrote = false;
  postWriteScrollTopReads = 0;
  expect(port.scrollToTurn?.(root, 'near-end')).toBe(true);
  expect(scrollCalls).toEqual([{ top: 800, behavior: 'instant' }]);
  expect(scrollTop).toBe(800);
  expect(postWriteScrollTopReads).toBe(0);
  expect(scrollHeightReads).toBe(1);
  expect(clientHeightReads).toBe(1);

  // Delayed native scroll event at the clamped offset must not cancel the deferred align frame.
  viewport.dispatchEvent(new Event('scroll'));
  scrollHeight = 1400;
  turnTop = 920;
  scrollCalls.length = 0;
  clientHeightReads = 0;
  scrollHeightReads = 0;
  wrote = false;
  postWriteScrollTopReads = 0;
  frames.splice(0).forEach(cb => cb());
  expect(scrollCalls).toEqual([{ top: 920, behavior: 'instant' }]);
  expect(scrollTop).toBe(920);
  expect(postWriteScrollTopReads).toBe(0);
  expect(scrollHeightReads).toBe(1);
  expect(clientHeightReads).toBe(1);

  // Smooth inline override takes the fallback scrollTop setter path with zero post-write readback.
  viewport.style.setProperty('scroll-behavior', 'smooth', 'important');
  turnTop = -50;
  clientHeight = 250;
  wrote = false;
  postWriteScrollTopReads = 0;
  expect(port.scrollToTurn?.(root, 'near-end')).toBe(true);
  expect(scrollTop).toBe(0);
  expect(postWriteScrollTopReads).toBe(0);
});

it('restore avoids post-write scrollTop readback and reuses cached clientHeight when positive', () => {
  const prevWorkspace = document.body.dataset.workspace;
  const prevDock = document.body.dataset.conversationDock;
  document.body.dataset.workspace = 'chat';
  delete document.body.dataset.conversationDock;

  const viewport = document.createElement('main');
  const root = document.createElement('article');
  const turn = document.createElement('section');
  turn.dataset.turnId = 'anchor';
  root.append(turn);
  viewport.append(root);
  document.body.append(viewport);
  let scrollHeight = 2000;
  let clientHeight = 200;
  let scrollTop = 100;
  let turnTop = 200;
  let wrote = false;
  let postWriteScrollTopReads = 0;
  let clientHeightReads = 0;
  let scrollHeightReads = 0;
  const scrollCalls: ScrollToOptions[] = [];
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => { scrollHeightReads += 1; return scrollHeight; } },
    scrollTop: {
      configurable: true,
      get: () => {
        if (wrote) postWriteScrollTopReads += 1;
        return scrollTop;
      },
      set: (value: number) => {
        wrote = true;
        scrollTop = Math.max(0, Math.min(value, Math.max(0, scrollHeight - clientHeight)));
      },
    },
  });
  viewport.scrollTo = ((options: ScrollToOptions) => {
    wrote = true;
    scrollCalls.push(options);
    if (typeof options.top === 'number') {
      scrollTop = Math.max(0, Math.min(options.top, Math.max(0, scrollHeight - clientHeight)));
    }
  }) as unknown as typeof viewport.scrollTo;
  viewport.getBoundingClientRect = () => ({ top: 0, bottom: clientHeight } as DOMRect);
  turn.getBoundingClientRect = () => ({ top: turnTop - scrollTop, bottom: turnTop - scrollTop + 100 } as DOMRect);
  const port = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => {
    port.dispose?.();
    viewport.remove();
    if (prevWorkspace === undefined) delete document.body.dataset.workspace;
    else document.body.dataset.workspace = prevWorkspace;
    if (prevDock === undefined) delete document.body.dataset.conversationDock;
    else document.body.dataset.conversationDock = prevDock;
  });

  port.suspendFollow?.();
  const snapshot = port.capture(root);

  // Natively anchored correction exceeding clientHeight / 2 reuses cached lastClientHeight (200) and skips post-write readback.
  scrollTop = 1000;
  turnTop = 1400; // nextOffset=400, previousOffset=100, correction=300 > 100
  clientHeightReads = 0;
  scrollHeightReads = 0;
  wrote = false;
  postWriteScrollTopReads = 0;
  scrollCalls.length = 0;
  port.restore(root, snapshot);
  expect(scrollCalls).toEqual([{ top: 1300, behavior: 'instant' }]);
  expect(clientHeightReads).toBe(0);
  expect(scrollHeightReads).toBe(1);
  expect(postWriteScrollTopReads).toBe(0);

  // Constructed while hidden under world workspace (lastClientHeight === 0): restore reads clientHeight once and caches it.
  port.dispose?.();
  document.body.dataset.workspace = 'world';
  scrollTop = 100;
  turnTop = 200;
  const hiddenPort = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => hiddenPort.dispose?.());
  expect(hiddenPort.cachedClientHeight?.()).toBeNull();
  document.body.dataset.workspace = 'chat';
  hiddenPort.suspendFollow?.();
  const hiddenSnap = hiddenPort.capture(root);
  scrollTop = 1000;
  turnTop = 1400;
  clientHeightReads = 0;
  scrollHeightReads = 0;
  wrote = false;
  postWriteScrollTopReads = 0;
  scrollCalls.length = 0;
  hiddenPort.restore(root, hiddenSnap);
  expect(clientHeightReads).toBe(1);
  expect(scrollHeightReads).toBe(1);
  expect(postWriteScrollTopReads).toBe(0);
  expect(scrollCalls).toEqual([{ top: 1300, behavior: 'instant' }]);
  expect(hiddenPort.cachedClientHeight?.()).toBe(200);
});

it('onScroll reads clientHeight only once per scroll event across all directions', () => {
  const viewport = document.createElement('main');
  document.body.append(viewport);
  let scrollHeight = 1000;
  let clientHeight = 200;
  let scrollTop = 800;
  let clientHeightReads = 0;
  Object.defineProperties(viewport, {
    clientHeight: { configurable: true, get: () => { clientHeightReads += 1; return clientHeight; } },
    scrollHeight: { configurable: true, get: () => scrollHeight },
    scrollTop: { configurable: true, get: () => scrollTop, set: (value: number) => { scrollTop = value; } },
  });
  const port = createConversationViewportPort(viewport, { scheduleAfterLayout: () => () => {} });
  cleanups.push(() => { port.dispose?.(); viewport.remove(); });

  // Zero-delta scroll
  clientHeightReads = 0;
  viewport.dispatchEvent(new Event('scroll'));
  expect(clientHeightReads).toBe(1);

  // Upward scroll while following (checks nearBottom(1))
  clientHeightReads = 0;
  scrollTop = 500;
  viewport.dispatchEvent(new Event('scroll'));
  expect(clientHeightReads).toBe(1);
  expect(port.following).toBe(false);

  // Downward scroll (checks nearBottom())
  clientHeightReads = 0;
  scrollTop = 800;
  viewport.dispatchEvent(new Event('scroll'));
  expect(clientHeightReads).toBe(1);
  expect(port.following).toBe(true);

  // Resize reflected inside onScroll
  clientHeightReads = 0;
  clientHeight = 180;
  scrollHeight = 900;
  scrollTop = 700;
  viewport.dispatchEvent(new Event('scroll'));
  expect(clientHeightReads).toBe(1);
  expect(port.cachedClientHeight?.()).toBe(180);
});
