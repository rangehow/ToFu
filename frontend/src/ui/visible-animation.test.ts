// @vitest-environment jsdom

import { describe, expect, it, vi } from 'vitest';
import {
  installPageVisibilityAnimationGuard,
  observeVisibleAnimation,
} from './visible-animation';

class FakeIntersectionObserver {
  static instances: FakeIntersectionObserver[] = [];
  readonly observed = new Set<Element>();
  disconnected = false;
  constructor(private readonly callback: IntersectionObserverCallback) {
    FakeIntersectionObserver.instances.push(this);
  }
  observe(target: Element): void { this.observed.add(target); }
  unobserve(target: Element): void { this.observed.delete(target); }
  disconnect(): void { this.disconnected = true; this.observed.clear(); }
  trigger(target: Element, isIntersecting: boolean): void {
    this.callback(
      [{ target, isIntersecting } as IntersectionObserverEntry],
      this as unknown as IntersectionObserver,
    );
  }
}

describe('visible-animation', () => {
  it('toggles documentElement data-page-hidden on visibilitychange and cleans up', () => {
    let state: DocumentVisibilityState = 'visible';
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => state,
    });
    const dispose = installPageVisibilityAnimationGuard(document);
    expect(document.documentElement.dataset.pageHidden).toBeUndefined();

    state = 'hidden';
    document.dispatchEvent(new Event('visibilitychange'));
    expect(document.documentElement.dataset.pageHidden).toBe('true');

    state = 'visible';
    document.dispatchEvent(new Event('visibilitychange'));
    expect(document.documentElement.dataset.pageHidden).toBeUndefined();

    state = 'hidden';
    document.dispatchEvent(new Event('visibilitychange'));
    dispose();
    expect(document.documentElement.dataset.pageHidden).toBeUndefined();
  });

  it('pauses offscreen and hidden animations and disconnects when last node unsubscribes', () => {
    FakeIntersectionObserver.instances = [];
    const originalIO = window.IntersectionObserver;
    const originalMatchMedia = window.matchMedia;
    let state: DocumentVisibilityState = 'visible';
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => state,
    });
    let reduced = false;
    const mediaListeners = new Set<() => void>();
    window.matchMedia = vi.fn().mockImplementation(() => ({
      get matches() { return reduced; },
      addEventListener: (_: string, fn: () => void) => mediaListeners.add(fn),
      removeEventListener: (_: string, fn: () => void) => mediaListeners.delete(fn),
    })) as unknown as typeof window.matchMedia;
    window.IntersectionObserver = FakeIntersectionObserver as unknown as typeof IntersectionObserver;

    try {
      const el = document.createElement('div');
      document.body.appendChild(el);
      const stop = observeVisibleAnimation(el);

      expect(el.dataset.visibleAnimation).toBe('');
      expect(el.style.getPropertyValue('--tofu-anim-state')).toBe('paused');
      const io = FakeIntersectionObserver.instances[0];
      expect(io.observed.has(el)).toBe(true);

      io.trigger(el, true);
      expect(el.style.getPropertyValue('--tofu-anim-state')).toBe('running');
      expect(el.style.getPropertyValue('--tofu-anim-will-change')).toBe('transform');

      // Hidden tab pauses even while intersecting
      state = 'hidden';
      document.dispatchEvent(new Event('visibilitychange'));
      expect(el.style.getPropertyValue('--tofu-anim-state')).toBe('paused');

      // Restoring tab resumes
      state = 'visible';
      document.dispatchEvent(new Event('visibilitychange'));
      expect(el.style.getPropertyValue('--tofu-anim-state')).toBe('running');

      // Reduced motion pauses
      reduced = true;
      for (const fn of mediaListeners) fn();
      expect(el.style.getPropertyValue('--tofu-anim-state')).toBe('paused');

      // Scrolled offscreen pauses
      reduced = false;
      io.trigger(el, false);
      expect(el.style.getPropertyValue('--tofu-anim-state')).toBe('paused');

      stop();
      expect(io.disconnected).toBe(true);
      expect(el.dataset.visibleAnimation).toBeUndefined();
      el.remove();
    } finally {
      window.IntersectionObserver = originalIO;
      window.matchMedia = originalMatchMedia;
    }
  });
});
