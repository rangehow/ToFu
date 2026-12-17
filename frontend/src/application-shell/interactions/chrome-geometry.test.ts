// @vitest-environment jsdom
/** Chrome geometry defers to ResizeObserver when present and avoids hidden/zero-height boot thrash. */
import { afterEach, expect, it, vi } from 'vitest';
import { createLifecycleScope } from '../../lifecycle';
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
    area,
    scope,
    ports,
    events,
    get offsetHeightReads() { return offsetHeightReads; },
    setHeight: (next: number) => { height = next; },
  };
}

it('defers initial measurement to ResizeObserver and ignores initial zero-height entries when unset', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const f = setupDom(96);
  installChromeGeometry(f.scope, document, f.ports);

  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  // Initial zero-height delivery with --input-area-h unset is a no-op.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');

  // Positive height updates --input-area-h after reading scroll state, without touching offsetHeight.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 112.4 }] }]);
  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('112px');
  expect(f.events).toEqual(['updateScrollButton', 'set:--input-area-h=112px']);

  // Same rounded height is skipped.
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 112.2 }] }]);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  // Transitioning from >0 back to 0 while visible resets to 0px once (existing contract).
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('0px');
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);

  // Teardown restores the property and disconnects the observer.
  f.scope.destroy();
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('');
  expect(FakeResizeObserver.live[0].observed.size).toBe(0);
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 140 }] }]);
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(2);
});

it('falls back synchronously when ResizeObserver is absent and skips hidden world workspace or unset zero height', () => {
  delete (document.defaultView as { ResizeObserver?: unknown }).ResizeObserver;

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
});

it('guards entry-less callbacks and zero-height transitions while hidden under the world workspace', () => {
  Object.defineProperty(document.defaultView!, 'ResizeObserver', {
    value: FakeResizeObserver, configurable: true, writable: true,
  });
  const f = setupDom(96);
  document.body.dataset.workspace = 'world';
  delete document.body.dataset.conversationDock;
  installChromeGeometry(f.scope, document, f.ports);

  FakeResizeObserver.deliver([]);
  expect(f.offsetHeightReads).toBe(0);
  expect(f.ports.updateScrollButton).not.toHaveBeenCalled();

  document.body.dataset.workspace = 'chat';
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 96 }] }]);
  expect(f.wrapper.style.getPropertyValue('--input-area-h')).toBe('96px');
  expect(f.ports.updateScrollButton).toHaveBeenCalledTimes(1);

  document.body.dataset.workspace = 'world';
  FakeResizeObserver.deliver([{ borderBoxSize: [{ blockSize: 0 }] }]);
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
