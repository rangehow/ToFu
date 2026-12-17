// @vitest-environment jsdom
/** Chrome geometry defers to ResizeObserver when present and avoids hidden/zero-height boot thrash. */
import { afterEach, expect, it, vi } from 'vitest';
import { createLifecycleScope, type LifecycleScope } from '../../lifecycle';
import { installChromeGeometry } from './chrome-geometry';

const cleanups: Array<() => void> = [];
afterEach(() => { cleanups.splice(0).reverse().forEach(dispose => dispose()); });

class FakeResizeObserver {
  static live: FakeResizeObserver[] = [];
  readonly observed = new Set<Element>();
  constructor(private readonly callback: ResizeObserverCallback) { FakeResizeObserver.live.push(this); }
  observe(target: Element) { this.observed.add(target); }
  unobserve(target: Element) { this.observed.delete(target); }
  disconnect() { this.observed.clear(); }
  static deliver(entries: Array<{ borderBoxSize?: Array<{ blockSize: number }> }> = []) {
    for (const observer of FakeResizeObserver.live) {
      if (observer.observed.size) observer.callback(
        entries as unknown as ResizeObserverEntry[],
        observer as unknown as ResizeObserver,
      );
    }
  }
}

function setupDom(initialHeight = 96) {
  const prevWorkspace = document.body.dataset.workspace;
  const prevDock = document.body.dataset.conversationDock;
  const prevLanding = document.documentElement.dataset.landing;
  const prevHash = window.location.hash;
  const wrapper = document.createElement('div');
  wrapper.className = 'chat-wrapper';
  const chat = document.createElement('div');
  chat.id = 'chatContainer';
  const area = document.createElement('div');
  area.className = 'input-area';
  wrapper.append(chat, area);
  document.body.append(wrapper);
  let height = initialHeight;
  let offsetHeightReads = 0;
  Object.defineProperty(area, 'offsetHeight', {
    configurable: true,
    get: () => { offsetHeightReads += 1; return height; },
  });
  const scope = createLifecycleScope(window);
  const events: string[] = [];
  const origSetProperty = wrapper.style.setProperty.bind(wrapper.style);
  wrapper.style.setProperty = (...args: Parameters<CSSStyleDeclaration['setProperty']>) => {
    events.push(`set:${args[0]}=${args[1]}`);
    return origSetProperty(...args);
  };
  const ports = {
    updateActiveTurn: vi.fn(),
    updateScrollButton: vi.fn(() => { events.push('updateScrollButton'); }),
    reportFailure: vi.fn(),
  };
  cleanups.push(() => {
    scope.destroy();
    wrapper.remove();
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
  return {
    wrapper,
    chat,
    area,
    scope,
    ports,
    events,
    get offsetHeightReads() { return offsetHeightReads; },
    setHeight: (next: number) => { height = next; },
  };
}

function stubFrames() {
  const frames = new Map<number, FrameRequestCallback>();
  let nextId = 1;
  const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation(callback => {
    const id = nextId++;
    frames.set(id, callback);
    return id;
  });
  const cafSpy = vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(id => {
    frames.delete(id);
  });
  cleanups.push(() => { rafSpy.mockRestore(); cafSpy.mockRestore(); });
  return {
    frames,
    rafSpy,
    cafSpy,
    flush: () => {
      const queued = [...frames.entries()];
      frames.clear();
      for (const [, callback] of queued) callback(0);
    },
  };
}

it('defers initial measurement to ResizeObserver and ignores initial zero-height entries when unset', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const raf = stubFrames();
  const f = setupDom(96);
  installChromeGeometry(f.scope, document, f.ports);

  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  // Initial zero-height delivery with --input-area-h unset is a no-op.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  // Positive height defers DOM writes to rAF and updates --input-area-h after reading scroll state, without touching offsetHeight.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 112.4 }] }]);
  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(raf.frames.size).toBe(1);
  raf.flush();
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('112px');
  expect(f.events).toEqual(['updateScrollButton', 'set:--input-area-h=112px']);

  // Same rounded height is skipped without scheduling a frame.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 112.2 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  // Transitioning from >0 back to 0 while visible resets to 0px once on rAF (existing contract).
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('112px');
  raf.flush();
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('0px');
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);

  // Teardown restores the property and disconnects the observer.
  f.scope.destroy();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(FakeResizeObserver.live[0].observed.size).toBe(0);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 140 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);
});

it('falls back synchronously when ResizeObserver is absent and skips hidden world workspace or unset zero height', () => {
  delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  const raf = stubFrames();

  const hidden = setupDom(96);
  document.body.dataset.workspace = 'world';
  delete document.body.dataset.conversationDock;
  installChromeGeometry(hidden.scope, document, hidden.ports);
  expect(hidden.offsetHeightReads).toBe(0);
  expect(hidden.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(hidden.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  hidden.scope.destroy();
  hidden.wrapper.remove();

  document.body.dataset.workspace = 'chat';
  const zero = setupDom(0);
  installChromeGeometry(zero.scope, document, zero.ports);
  expect(zero.offsetHeightReads).toBe(1);
  expect(zero.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(zero.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  zero.scope.destroy();
  zero.wrapper.remove();

  const visible = setupDom(88);
  installChromeGeometry(visible.scope, document, visible.ports);
  expect(visible.offsetHeightReads).toBe(1);
  expect(visible.ports.updateScrollButton).toHaveBeenCalledTimes(1);
  expect(visible.wrapper.style.getPropertyValue('--input-area-h')).toBe('88px');
  expect(raf.rafSpy).not.toHaveBeenCalled();
});

it('guards entry-less callbacks and zero-height transitions while hidden under the world workspace', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const raf = stubFrames();
  const f = setupDom(96);
  document.body.dataset.workspace = 'world';
  delete document.body.dataset.conversationDock;
  installChromeGeometry(f.scope, document, f.ports);

  FakeResizeObserver.deliver([]);
  expect(raf.frames.size).toBe(0);
  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();

  document.body.dataset.workspace = 'chat';
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 96 }] }]);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  raf.flush();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('96px');
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  document.body.dataset.workspace = 'world';
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('96px');
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);
});

it('reports ResizeObserver observe failure and falls back synchronously when visible', () => {
  const fault = new Error('observe fault');
  let disconnected = false;
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    configurable: true,
    writable: true,
    value: class {
      observe() { throw fault; }
      disconnect() { disconnected = true; }
    },
  });
  const f = setupDom(72);
  document.body.dataset.workspace = 'chat';
  f.wrapper.style.setProperty('--input-area-h', '40px');
  installChromeGeometry(f.scope, document, f.ports);
  expect(disconnected).toBe(true);
  expect(f.ports.reportFailure).toHaveBeenCalledWith(fault);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('72px');
  f.scope.destroy();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('40px');
});

it('scopes --input-area-h writes and teardown cleanup to #scrollToBottomBtn without touching wrapper.style', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const raf = stubFrames();
  const f = setupDom(96);
  const button = document.createElement('button');
  button.id = 'scrollToBottomBtn';
  button.className = 'scroll-to-bottom-btn';
  f.wrapper.append(button);
  const wrapperSet = vi.spyOn(f.wrapper.style, 'setProperty');
  const wrapperRemove = vi.spyOn(f.wrapper.style, 'removeProperty');
  const origBtnSet = button.style.setProperty.bind(button.style);
  button.style.setProperty = (...args: Parameters<CSSStyleDeclaration['setProperty']>) => {
    f.events.push(`btn:${args[0]}=${args[1]}`);
    return origBtnSet(...args);
  };

  installChromeGeometry(f.scope, document, f.ports);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 124.6 }] }]);
  expect(button.style.getPropertyValue('--input-area-h')).toBe('');
  raf.flush();

  expect(button.style.getPropertyValue('--input-area-h')).toBe('125px');
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(wrapperSet).not.toHaveBeenCalled();
  expect(wrapperRemove).not.toHaveBeenCalled();
  expect(f.events).toEqual(['updateScrollButton', 'btn:--input-area-h=125px']);

  // Duplicate rounded height stays a no-op on the leaf button.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 125.1 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  f.scope.destroy();
  expect(button.style.getPropertyValue('--input-area-h')).toBe('');
  expect(wrapperSet).not.toHaveBeenCalled();
  expect(wrapperRemove).not.toHaveBeenCalled();

  // Re-installing over a prior inline value restores the button property and forwards its priority.
  button.style.setProperty('--input-area-h', '48px');
  const getPriority = vi.spyOn(button.style, 'getPropertyPriority').mockReturnValue('important');
  const setCalls: Array<Parameters<CSSStyleDeclaration['setProperty']>> = [];
  button.style.setProperty = (...args: Parameters<CSSStyleDeclaration['setProperty']>) => {
    setCalls.push(args);
    return origBtnSet(...args);
  };
  const secondScope = createLifecycleScope(window);
  cleanups.push(() => { getPriority.mockRestore(); secondScope.destroy(); });
  installChromeGeometry(secondScope, document, f.ports);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 132 }] }]);
  raf.flush();
  expect(button.style.getPropertyValue('--input-area-h')).toBe('132px');
  secondScope.destroy();
  getPriority.mockRestore();
  expect(button.style.getPropertyValue('--input-area-h')).toBe('48px');
  expect(setCalls.at(-1)).toEqual(['--input-area-h', '48px', 'important']);
  expect(wrapperSet).not.toHaveBeenCalled();
  expect(wrapperRemove).not.toHaveBeenCalled();
});

it('falls back to .scroll-to-bottom-btn and resolves #scrollToBottomBtn via wrapper.ownerDocument', () => {
  delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;
  const f = setupDom(84);
  const classButton = document.createElement('button');
  classButton.className = 'scroll-to-bottom-btn';
  f.wrapper.append(classButton);
  const wrapperSet = vi.spyOn(f.wrapper.style, 'setProperty');

  installChromeGeometry(f.scope, document, f.ports);
  expect(classButton.style.getPropertyValue('--input-area-h')).toBe('84px');
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(wrapperSet).not.toHaveBeenCalled();
  f.scope.destroy();
  expect(classButton.style.getPropertyValue('--input-area-h')).toBe('');

  // A detached document resolves its own #scrollToBottomBtn rather than the global document's.
  const globalButton = document.createElement('button');
  globalButton.id = 'scrollToBottomBtn';
  document.body.append(globalButton);
  cleanups.push(() => globalButton.remove());

  const detachedDoc = document.implementation.createHTMLDocument('detached');
  const detachedWrapper = detachedDoc.createElement('div');
  detachedWrapper.className = 'chat-wrapper';
  const detachedArea = detachedDoc.createElement('div');
  detachedArea.className = 'input-area';
  Object.defineProperty(detachedArea, 'offsetHeight', { configurable: true, get: () => 92 });
  const detachedButton = detachedDoc.createElement('button');
  detachedButton.id = 'scrollToBottomBtn';
  detachedWrapper.append(detachedArea, detachedButton);
  detachedDoc.body.append(detachedWrapper);
  const detachedScope = createLifecycleScope(window);
  cleanups.push(() => detachedScope.destroy());

  installChromeGeometry(detachedScope, detachedDoc, f.ports);
  expect(detachedButton.style.getPropertyValue('--input-area-h')).toBe('92px');
  expect(detachedWrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(globalButton.style.getPropertyValue('--input-area-h')).toBe('');
  detachedScope.destroy();
  expect(detachedButton.style.getPropertyValue('--input-area-h')).toBe('');
});

it('skips #chatContainer scroll callbacks while hidden by world workspace and preserves visible single-frame coalescing', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const frames: FrameRequestCallback[] = [];
  const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation(callback => {
    frames.push(callback);
    return frames.length;
  });
  const cafSpy = vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => {});
  cleanups.push(() => { rafSpy.mockRestore(); cafSpy.mockRestore(); });
  const flush = () => frames.splice(0).forEach(callback => callback(0));

  const f = setupDom(96);
  document.body.dataset.workspace = 'world';
  delete document.body.dataset.conversationDock;
  installChromeGeometry(f.scope, document, f.ports);

  f.chat.dispatchEvent(new Event('scroll'));
  f.chat.dispatchEvent(new Event('scroll'));
  expect(frames).toHaveLength(1);
  flush();
  expect(f.ports.updateActiveTurn).not.toHaveBeenCalled();
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();

  // Returning to chat still schedules a single coalesced frame for scroll bursts (frame latch was cleared).
  document.body.dataset.workspace = 'chat';
  f.chat.dispatchEvent(new Event('scroll'));
  f.chat.dispatchEvent(new Event('scroll'));
  expect(frames).toHaveLength(1);
  flush();
  expect(f.ports.updateActiveTurn).toHaveBeenCalledTimes(1);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  // Hiding into world workspace before a queued scroll frame runs suppresses both callbacks.
  f.chat.dispatchEvent(new Event('scroll'));
  expect(frames).toHaveLength(1);
  document.body.dataset.workspace = 'world';
  flush();
  expect(f.ports.updateActiveTurn).toHaveBeenCalledTimes(1);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  // Docked chat inside world workspace remains visible and updates normally.
  document.body.dataset.conversationDock = 'chat';
  f.chat.dispatchEvent(new Event('scroll'));
  flush();
  expect(f.ports.updateActiveTurn).toHaveBeenCalledTimes(2);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);
});

it('coalesces ResizeObserver deliveries into one rAF flush and cancels writes on revert or abort', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const raf = stubFrames();
  const f = setupDom(96);
  installChromeGeometry(f.scope, document, f.ports);

  // Two ResizeObserver deliveries before rAF cause zero synchronous writes and coalesce into one frame.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 104.2 }] }]);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(f.events).toEqual([]);
  expect(raf.frames.size).toBe(1);

  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 128.7 }] }]);
  expect(raf.frames.size).toBe(1);
  expect(raf.rafSpy).toHaveBeenCalledTimes(1);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  raf.flush();
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('129px');
  expect(f.events).toEqual(['updateScrollButton', 'set:--input-area-h=129px']);

  // Unchanged subsequent delivery schedules no frame and skips redundant setProperty.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 129.1 }] }]);
  expect(raf.frames.size).toBe(0);
  expect(f.events).toEqual(['updateScrollButton', 'set:--input-area-h=129px']);

  // Reverting to the already-applied height before rAF cancels the pending flush.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 150 }] }]);
  expect(raf.frames.size).toBe(1);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 129 }] }]);
  expect(raf.frames.size).toBe(0);
  raf.flush();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('129px');
  expect(f.events).toEqual(['updateScrollButton', 'set:--input-area-h=129px']);

  // Aborting the scope before rAF cancels the frame and performs zero writes even if the callback fires.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 160 }] }]);
  expect(raf.frames.size).toBe(1);
  const queued = [...raf.frames.values()][0];
  f.events.length = 0;
  f.scope.destroy();
  expect(raf.frames.size).toBe(0);
  queued(0);
  expect(f.events).toEqual([]);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  // A queued frame firing after scope.signal.aborted without host cancelFrame still performs zero writes.
  f.wrapper.remove();
  FakeResizeObserver.live = [];
  const manual = setupDom(96);
  const controller = new AbortController();
  const manualFrames: FrameRequestCallback[] = [];
  const manualScope: LifecycleScope = {
    signal: controller.signal,
    pendingTasks: { timeouts: 0, intervals: 0, frames: 0 },
    listen() {},
    interval: () => 0,
    timeout: () => 0,
    frame: callback => { manualFrames.push(callback); return manualFrames.length; },
    cancelTimeout() {},
    cancelInterval() {},
    cancelFrame() {},
    add() {},
    destroy() { controller.abort(); },
  };
  installChromeGeometry(manualScope, document, manual.ports);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 140 }] }]);
  expect(manualFrames).toHaveLength(1);
  controller.abort();
  manualFrames[0](0);
  expect(manual.events).toEqual([]);
  expect(manual.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(manual.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  // Returning to zero while --input-area-h is still unset cancels the pending frame.
  manual.wrapper.remove();
  FakeResizeObserver.live = [];
  const unset = setupDom(96);
  installChromeGeometry(unset.scope, document, unset.ports);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 140 }] }]);
  expect(raf.frames.size).toBe(1);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(raf.frames.size).toBe(0);
  raf.flush();
  expect(unset.events).toEqual([]);
  expect(unset.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
});
