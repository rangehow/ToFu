// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createPageWakeCoordinator, type PageWakeEvent } from './page-wake-coordinator';

describe('PageWakeCoordinator', () => {
  it('registers one visibilitychange and one online listener regardless of subscriber count and coalesces burst wakes', async () => {
    const docListeners = new Map<string, Set<EventListener>>();
    const winListeners = new Map<string, Set<EventListener>>();
    let hidden = true;
    const fakeDoc = {
      get hidden() { return hidden; },
      get visibilityState() { return hidden ? 'hidden' as DocumentVisibilityState : 'visible' as DocumentVisibilityState; },
      addEventListener: vi.fn((type: string, fn: EventListener) => {
        let set = docListeners.get(type);
        if (!set) { set = new Set(); docListeners.set(type, set); }
        set.add(fn);
      }),
      removeEventListener: vi.fn((type: string, fn: EventListener) => {
        docListeners.get(type)?.delete(fn);
      }),
    };
    const fakeWin = {
      addEventListener: vi.fn((type: string, fn: EventListener) => {
        let set = winListeners.get(type);
        if (!set) { set = new Set(); winListeners.set(type, set); }
        set.add(fn);
      }),
      removeEventListener: vi.fn((type: string, fn: EventListener) => {
        winListeners.get(type)?.delete(fn);
      }),
    };
    const coord = createPageWakeCoordinator({
      document: fakeDoc,
      window: fakeWin,
      navigator: { onLine: true },
    });

    const eventsA: PageWakeEvent[] = [];
    const eventsB: PageWakeEvent[] = [];
    const unsubA = coord.onWake((ev) => eventsA.push(ev));
    const unsubB = coord.subscribe((ev) => eventsB.push(ev));

    expect(fakeDoc.addEventListener).toHaveBeenCalledTimes(1);
    expect(fakeWin.addEventListener).toHaveBeenCalledTimes(1);
    expect(coord.subscriberCount()).toBe(2);

    // Simultaneous laptop wake: visibilitychange(visible) + online fire in the same turn.
    hidden = false;
    for (const fn of docListeners.get('visibilitychange') ?? []) fn(new Event('visibilitychange'));
    for (const fn of winListeners.get('online') ?? []) fn(new Event('online'));

    await Promise.resolve();
    expect(eventsA).toHaveLength(1);
    expect(eventsB).toHaveLength(1);
    expect(eventsA[0].reasons.has('visible')).toBe(true);
    expect(eventsA[0].reasons.has('online')).toBe(true);

    // Hidden transition notifies subscribe() but not onWake().
    hidden = true;
    for (const fn of docListeners.get('visibilitychange') ?? []) fn(new Event('visibilitychange'));
    await Promise.resolve();
    expect(eventsA).toHaveLength(1);
    expect(eventsB).toHaveLength(2);
    expect(eventsB[1].visible).toBe(false);

    unsubA();
    unsubB();
    expect(fakeDoc.removeEventListener).toHaveBeenCalledTimes(1);
    expect(fakeWin.removeEventListener).toHaveBeenCalledTimes(1);
    coord.dispose();
  });

  it('does not fire onWake when native WebView reports effectively hidden despite document.hidden === false', async () => {
    const docListeners = new Map<string, Set<EventListener>>();
    const winListeners = new Map<string, Set<EventListener>>();
    let effectiveHidden = true;
    const fakeWin = {
      __tofuEffectiveHidden: () => effectiveHidden,
      addEventListener: vi.fn((type: string, fn: EventListener) => {
        let set = winListeners.get(type);
        if (!set) { set = new Set(); winListeners.set(type, set); }
        set.add(fn);
      }),
      removeEventListener: vi.fn((type: string, fn: EventListener) => {
        winListeners.get(type)?.delete(fn);
      }),
    };
    const fakeDoc = {
      hidden: false,
      visibilityState: 'visible' as DocumentVisibilityState,
      defaultView: fakeWin as unknown as Window,
      addEventListener: vi.fn((type: string, fn: EventListener) => {
        let set = docListeners.get(type);
        if (!set) { set = new Set(); docListeners.set(type, set); }
        set.add(fn);
      }),
      removeEventListener: vi.fn((type: string, fn: EventListener) => {
        docListeners.get(type)?.delete(fn);
      }),
    };
    const coord = createPageWakeCoordinator({
      document: fakeDoc,
      window: fakeWin,
      navigator: { onLine: true },
    });
    const wakes: PageWakeEvent[] = [];
    const unsub = coord.onWake((ev) => wakes.push(ev));

    // Native app backgrounds WebView while document.hidden is still false -> MUST NOT wake!
    for (const fn of docListeners.get('visibilitychange') ?? []) fn(new Event('visibilitychange'));
    await Promise.resolve();
    expect(wakes).toHaveLength(0);

    // Native app foregrounds WebView -> wakes cleanly!
    effectiveHidden = false;
    for (const fn of docListeners.get('visibilitychange') ?? []) fn(new Event('visibilitychange'));
    await Promise.resolve();
    expect(wakes).toHaveLength(1);
    expect(wakes[0].visible).toBe(true);

    unsub();
    coord.dispose();
  });
});
